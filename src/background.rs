//! Keeps exact uses fresh without anyone asking or waiting: a command that notices changed files starts the
//! analysis as a separate idle-priority process and returns at once. Only one analysis runs at a time.
use crate::config::Config;
use crate::exact;
use crate::targets::{self, Target};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SCHEMA: &str =
    "CREATE TABLE analysis_attempt(name TEXT PRIMARY KEY, time INTEGER NOT NULL);
CREATE TABLE analysis_run(ended INTEGER NOT NULL, name TEXT NOT NULL, seconds INTEGER NOT NULL);";

/// After an analysis that took T, the next one waits this many times T: however many worktrees there are, the
/// background work never takes more than a fifth of the time.
const REST: i64 = 4;

/// Held while an analysis runs. The operating system releases it even if the process is killed.
pub struct Lock(#[expect(dead_code, reason = "held, not read")] File);

#[derive(PartialEq)]
pub enum Wait {
    No,
    /// Long enough to outlast a command that only looks whether an analysis is running.
    Briefly,
    Always,
}

/// `None`: another analysis is running.
pub fn lock(config: &Config, wait: Wait) -> Result<Option<Lock>> {
    let path = config.database.with_extension("analyze.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    if wait == Wait::Always {
        file.lock()?;
        return Ok(Some(Lock(file)));
    }
    for attempt in 0.. {
        match file.try_lock() {
            Ok(()) => return Ok(Some(Lock(file))),
            Err(TryLockError::WouldBlock) if wait == Wait::Briefly && attempt < 50 => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(TryLockError::WouldBlock) => break,
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    Ok(None)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn is_stale(db: &Connection, t: &Target) -> Result<bool> {
    if t.main.is_some() {
        // A worktree that changed nothing in this project is already described by the main tree.
        let q = "SELECT EXISTS(SELECT 1 FROM file WHERE path>=?1 AND path<?2)";
        if !db.query_row(q, [format!("{}/", t.name), format!("{}0", t.name)], |r| {
            r.get::<_, bool>(0)
        })? {
            return Ok(false);
        }
    }
    let seen: Option<String> = db
        .query_row("SELECT seen FROM analysis WHERE name=?1", [&t.name], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(match seen {
        Some(seen) => seen != exact::fingerprint(db, &t.name)?,
        None => true,
    })
}

/// Remembers how long an analysis kept the computer busy.
pub fn note_run(db: &Connection, name: &str, seconds: u64) -> Result<()> {
    db.execute(
        "INSERT INTO analysis_run VALUES(?1,?2,?3)",
        rusqlite::params![now(), name, seconds as i64],
    )?;
    db.execute("DELETE FROM analysis_run WHERE ended<?1", [now() - 86_400])?;
    Ok(())
}

/// (runs, seconds) in the last 24 hours
pub fn load(db: &Connection) -> Result<(i64, i64)> {
    Ok(db.query_row(
        "SELECT count(*),coalesce(sum(seconds),0) FROM analysis_run WHERE ended>=?1",
        [now() - 86_400],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

fn is_resting(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM analysis_run WHERE ended+seconds*?1>?2)",
        [REST, now()],
        |r| r.get(0),
    )?)
}

/// The project that is due, if any. Claiming it is atomic, so of many agents asking at once one starts the run.
fn claim(config: &Config, db: &Connection) -> Result<Option<String>> {
    if is_resting(db)? {
        return Ok(None);
    }
    let mut due = vec![];
    for t in targets::all(config) {
        let Some(minutes) = t.settings.auto_minutes else {
            continue;
        };
        let last: i64 = db
            .query_row(
                "SELECT time FROM analysis_attempt WHERE name=?1",
                [&t.name],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if last <= now() - minutes as i64 * 60 {
            due.push((last, minutes, t));
        }
    }
    // The one that has waited longest, so that none is forgotten when there are many.
    due.sort_by_key(|d| d.0);
    for (_, minutes, t) in due {
        if !is_stale(db, &t)? {
            continue;
        }
        let claimed = db.execute(
            "INSERT INTO analysis_attempt VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET time=?2 WHERE time<=?2-?3",
            rusqlite::params![t.name, now(), minutes as i64 * 60],
        )?;
        if claimed > 0 {
            return Ok(Some(t.name));
        }
    }
    Ok(None)
}

/// Starts an analysis if one is due. Returns the project name.
pub fn start_if_due(
    config: &Config,
    config_path: &Path,
    db: &Connection,
) -> Result<Option<String>> {
    if config.analyze.iter().all(|a| a.auto_minutes.is_none()) || lock(config, Wait::No)?.is_none()
    {
        return Ok(None);
    }
    let Some(name) = claim(config, db)? else {
        return Ok(None);
    };
    start(config, config_path, &name)?;
    Ok(Some(name))
}

/// Analyzes one project in a process of its own, at the lowest priority.
pub fn start(config: &Config, config_path: &Path, name: &str) -> Result<()> {
    let log = File::create(log_path(config))?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("--config")
        .arg(std::path::absolute(config_path)?)
        .args(["analyze", name, "--background"]);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    detach(&mut cmd, Priority::Idle);
    cmd.spawn()
        .context("cannot start the background analysis")?;
    Ok(())
}

/// Where the last background run wrote its error, if it had one.
pub fn log_path(config: &Config) -> PathBuf {
    config.database.with_extension("analyze.log")
}

pub enum Priority {
    Idle,
    Normal,
}

/// Lets a process outlive this one, without a window.
#[cfg(windows)]
pub fn detach(cmd: &mut Command, priority: Priority) {
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    // Windows hands every inheritable handle to the child. If ours are pipes, whoever reads our answer would
    // wait until the analysis ends.
    for handle in [
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
        std::io::stdin().as_raw_handle(),
    ] {
        if !handle.is_null() {
            // SAFETY: a standard handle of this process; only its inherit flag (1) is cleared.
            unsafe { SetHandleInformation(handle.cast(), 1, 0) };
        }
    }
    let priority = match priority {
        Priority::Idle => 0x40,
        Priority::Normal => 0,
    };
    cmd.creation_flags(0x0800_0000 | priority); // no window
}

#[cfg(not(windows))]
pub fn detach(cmd: &mut Command, _: Priority) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}
