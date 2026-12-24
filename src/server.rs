//! An optional process that keeps the index open and lets the operating system say when files change, so a question
//! does not have to look at every file first. It starts with the first question and ends by itself.
//!
//! Watching decides only *whether* to look, never what is found: any relevant change makes the next answer do the
//! same full scan the command line does. A scan every now and then covers what a watcher can miss.
use crate::answer::{self, Args};
use crate::config::Config;
use crate::{background, branches, index, journal, myelin, usage};
use anyhow::Result;
use interprocess::local_socket::{GenericNamespaced, ListenerOptions, Name, Stream, prelude::*};
use notify::{RecursiveMode, Watcher};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, mpsc};
use std::time::{Duration, Instant, SystemTime};

/// Raise when `Args` or `Reply` change in a way the other side cannot read.
const PROTOCOL: u32 = 1;
/// Look at the disk at least this often, whatever the watcher says.
const RESCAN: Duration = Duration::from_secs(60);
/// macOS reports changes a moment late, so there a question looks at the disk itself; the watcher only does the work
/// ahead of it.
const REPORTED_AT_ONCE: bool = !cfg!(target_os = "macos");
const IDLE: Duration = Duration::from_secs(30 * 60);
/// A question that takes longer than this is answered by the asking process itself.
const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Serialize, Deserialize)]
struct Request {
    protocol: u32,
    args: Args,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Answer(String),
    /// Not for this server: it is being replaced, or speaks another version.
    AskElsewhere,
}

fn name(config: &Config) -> Result<Name<'static>> {
    let mut hash = std::hash::DefaultHasher::new();
    std::path::absolute(&config.database)?
        .to_string_lossy()
        .replace('\\', "/")
        .to_lowercase()
        .hash(&mut hash);
    Ok(format!("dubsar-{:016x}", hash.finish()).to_ns_name::<GenericNamespaced>()?)
}

// ---------- asking ----------

pub enum Reached {
    Answer(String),
    /// There is no server.
    Nobody,
    /// There is one, but it did not answer.
    Failed,
}

pub fn ask(config: &Config, args: &Args) -> Reached {
    let Ok(name) = name(config) else {
        return Reached::Nobody;
    };
    let Ok(stream) = Stream::connect(name) else {
        return Reached::Nobody;
    };
    let request = Request {
        protocol: PROTOCOL,
        args: args.clone(),
    };
    // Reading from a pipe has no time limit of its own.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let exchange = || -> Result<Reply> {
            let mut stream = BufReader::new(stream);
            let line = serde_json::to_string(&request)? + "\n";
            stream.get_mut().write_all(line.as_bytes())?;
            let mut reply = String::new();
            stream.read_line(&mut reply)?;
            Ok(serde_json::from_str(&reply)?)
        };
        let _ = tx.send(exchange());
    });
    match rx.recv_timeout(PATIENCE) {
        Ok(Ok(Reply::Answer(text))) => Reached::Answer(text),
        _ => Reached::Failed,
    }
}

fn lock_path(config: &Config) -> PathBuf {
    config.database.with_extension("server.lock")
}

pub fn log_path(config: &Config) -> PathBuf {
    config.database.with_extension("server.log")
}

/// Held by the one server of this index. The operating system releases it if the process dies.
fn lock(config: &Config) -> Option<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(config))
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Starts a server and does not wait for it. Failing is fine: questions are answered without one.
pub fn start(config: &Config, config_path: &Path) {
    if lock(config).is_none() {
        return; // one is starting or ending
    }
    let run = || -> Result<()> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("--config")
            .arg(std::path::absolute(config_path)?)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(log_path(config))?);
        // Not in the asking agent's directory: a running process keeps its directory from being removed.
        if let Some(dir) = std::path::absolute(&config.database)?.parent() {
            cmd.current_dir(dir);
        }
        background::detach(&mut cmd, background::Priority::Normal);
        cmd.spawn()?;
        Ok(())
    };
    let _ = run();
}

// ---------- which changes matter ----------

fn normal(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/").to_lowercase();
    path.trim_start_matches("//?/")
        .trim_end_matches('/')
        .to_string()
}

/// The ways a watcher may write this path: macOS resolves links (`/var` is `/private/var`), the others do not.
fn as_reported(path: &Path) -> Vec<String> {
    let mut out = vec![normal(path)];
    if cfg!(target_os = "macos") {
        out.extend(path.canonicalize().ok().map(|p| normal(&p)));
        out.dedup();
    }
    out
}

fn inside<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(dir)?;
    if rest.is_empty() {
        return Some(rest);
    }
    rest.strip_prefix('/')
}

/// The places the index is made of, as they are now.
#[derive(Default)]
struct Places {
    /// Directories and files that are indexed.
    indexed: Vec<String>,
    /// Git directories shared by all worktrees.
    git: Vec<String>,
}

impl Places {
    fn new(config: &Config) -> Places {
        let mut out = Places {
            indexed: config
                .root
                .iter()
                .flat_map(|r| as_reported(&r.path))
                .collect(),
            git: vec![],
        };
        for repo in &config.repo {
            out.git.extend(
                branches::shared_git_dir(&repo.path)
                    .iter()
                    .flat_map(|d| as_reported(d)),
            );
            for tree in branches::active(repo).1 {
                out.indexed.extend(
                    repo.dirs
                        .iter()
                        .flat_map(|d| as_reported(&tree.path.join(d))),
                );
            }
        }
        out
    }

    /// Could a change here change an answer? In doubt yes; a scan costs less than a wrong answer.
    fn matters(&self, config: &Config, path: &Path) -> bool {
        let path = normal(path);
        for git in &self.git {
            if let Some(rest) = inside(&path, git) {
                let file = rest.rsplit('/').next().unwrap_or("");
                return matches!(file, "head" | "index" | "gitdir")
                    || rest == "worktrees"
                    || rest.rsplit_once('/').is_some_and(|x| x.0 == "worktrees");
            }
        }
        self.indexed.iter().any(|dir| {
            // the place itself or a directory above it was moved, removed or put back
            if inside(dir, &path).is_some() {
                return true;
            }
            let Some(rest) = inside(&path, dir) else {
                return false;
            };
            let (dirs, file) = rest.rsplit_once('/').unwrap_or(("", rest));
            if dirs.split('/').any(|d| !d.is_empty() && skips(config, d)) || skips(config, file) {
                return false;
            }
            // without an extension it may be a directory
            file.rsplit_once('.').is_none_or(|(_, ext)| {
                ext.is_empty() || config.root.iter().any(|r| r.ext.iter().any(|e| e == ext))
            })
        })
    }
}

/// Names are compared without case here, so a skipped `Target` must not hide an indexed `target` or the reverse.
fn skips(config: &Config, name: &str) -> bool {
    name.starts_with('.') || config.skip_dirs.iter().any(|p| p == name) && config.skips_dir(name)
}

/// What to watch (directory -> with everything below it): few and high directories. On Windows a watched directory
/// keeps the directories *above* it from being renamed or removed, so a worktree is never watched itself, only the
/// directory that contains it.
fn watched(config: &Config) -> BTreeMap<PathBuf, bool> {
    let above = |p: &Path| p.parent().map(Path::to_path_buf);
    let mut deep: Vec<PathBuf> = vec![];
    let mut flat: Vec<PathBuf> = vec![];
    for r in &config.root {
        if config
            .repo
            .iter()
            .any(|repo| r.path.starts_with(&repo.path))
        {
            continue;
        }
        if r.path.is_file() {
            flat.extend(above(&r.path));
        } else {
            deep.push(r.path.clone());
        }
    }
    for repo in &config.repo {
        deep.extend(above(&repo.path));
        deep.extend(branches::shared_git_dir(&repo.path));
        let trees = branches::active(repo).1;
        deep.extend(trees.iter().filter_map(|t| above(&t.path)));
    }
    deep.retain(|p| p.is_dir());
    deep.sort_by_key(|p| normal(p));
    // sorted, so a directory comes before everything inside it
    let mut out: BTreeMap<PathBuf, bool> = BTreeMap::new();
    for (path, all) in deep
        .into_iter()
        .map(|p| (p, true))
        .chain(flat.into_iter().map(|p| (p, false)))
    {
        let covered = out.iter().any(|(q, q_all)| {
            inside(&normal(&path), &normal(q)).is_some_and(|rest| *q_all || rest.is_empty())
        });
        if !covered {
            out.insert(path, all);
        }
    }
    out
}

// ---------- serving ----------

/// What the last scan found, and which changes it has seen.
struct Fresh {
    seen: u64,
    scanned: Option<Instant>,
    /// Repeated in every answer until a scan comes without them.
    warnings: Vec<String>,
    watcher: notify::RecommendedWatcher,
    watching: BTreeMap<PathBuf, bool>,
}

struct Server {
    config: Config,
    config_path: PathBuf,
    /// Counts relevant changes on disk.
    changes: Arc<AtomicU64>,
    /// Changes the watcher did not report but a scan found.
    missed: AtomicU64,
    scans: AtomicU64,
    places: Arc<RwLock<Places>>,
    fresh: Mutex<Fresh>,
    idle_connections: Mutex<Vec<(Connection, Connection)>>,
    usage: Mutex<Option<Connection>>,
    last_question: Mutex<Instant>,
    /// Program and config as they were at the start.
    born: Vec<(PathBuf, Option<SystemTime>)>,
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A thread that panicked leaves nothing half done here: the next scan starts over.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn modified(path: &Path) -> Option<SystemTime> {
    path.metadata().ok()?.modified().ok()
}

impl Server {
    fn is_replaced(&self) -> bool {
        self.born.iter().any(|(path, time)| modified(path) != *time)
    }

    fn connections(&self) -> Result<(Connection, Connection)> {
        if let Some(c) = held(&self.idle_connections).pop() {
            return Ok(c);
        }
        Ok((
            index::open(&self.config.database)?,
            journal::open(&self.config)?,
        ))
    }

    /// Watches what the index is made of now. `false`: something cannot be watched.
    fn watch(&self, fresh: &mut Fresh) -> bool {
        let wanted = watched(&self.config);
        let old = std::mem::take(&mut fresh.watching);
        for (path, all) in old {
            if wanted.get(&path) == Some(&all) {
                fresh.watching.insert(path, all);
            } else {
                let _ = fresh.watcher.unwatch(&path);
            }
        }
        let mut complete = true;
        for (path, all) in wanted {
            if fresh.watching.contains_key(&path) {
                continue;
            }
            let mode = if all {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            match fresh.watcher.watch(&path, mode) {
                Ok(()) => drop(fresh.watching.insert(path, all)),
                Err(_) => complete = false,
            }
        }
        complete
    }

    /// Scans if anything may have changed since the last scan.
    fn refresh(&self, db: &mut Connection) -> Result<index::Report> {
        let mut fresh = held(&self.fresh);
        // Read before scanning: what changes during the scan makes the next one necessary.
        let changes = self.changes.load(SeqCst);
        let quiet = changes == fresh.seen;
        if REPORTED_AT_ONCE && quiet && fresh.scanned.is_some_and(|t| t.elapsed() < RESCAN) {
            return Ok(index::Report {
                warnings: fresh.warnings.clone(),
                ..Default::default()
            });
        }
        let watching = self.watch(&mut fresh);
        self.scans.fetch_add(1, SeqCst);
        *self.places.write().unwrap_or_else(|e| e.into_inner()) = Places::new(&self.config);
        let report = index::refresh(&self.config, db)?;
        // What is not watched has to be looked at every time.
        if report.incomplete || !watching {
            return Ok(report);
        }
        if REPORTED_AT_ONCE
            && quiet
            && fresh.scanned.is_some()
            && self.changes.load(SeqCst) == changes
        {
            self.missed
                .fetch_add((report.updated + report.removed) as u64, SeqCst);
        }
        fresh.seen = changes;
        fresh.scanned = Some(Instant::now());
        fresh.warnings = report.warnings.clone();
        Ok(report)
    }

    fn answer(&self, args: &Args) -> Result<answer::Answer> {
        let (mut db, mut journal) = self.connections()?;
        let report = self.refresh(&mut db)?;
        let mut answer = answer::answer(&self.config, &db, &mut journal, args, &report)?;
        if args.command == "status" {
            answer.text.push_str(&format!(
                "answered by the server; the watcher missed {} changes, {} scans since the start\n",
                self.missed.load(SeqCst),
                self.scans.load(SeqCst)
            ));
        }
        held(&self.idle_connections).push((db, journal));
        Ok(answer)
    }

    /// Counting is not worth failing for.
    fn count(&self, args: &Args, answer: &answer::Answer, took: Duration) -> Result<()> {
        let (db, journal) = self.connections()?;
        let mut usage = held(&self.usage);
        if usage.is_none() {
            *usage = Some(usage::open(&self.config)?);
        }
        if let Some(u) = usage.as_ref() {
            myelin::walk(u, &journal, &db, args, &answer.files)?;
            usage::note(u, &db, args, &answer.text, &answer.files, took)?;
        }
        held(&self.idle_connections).push((db, journal));
        Ok(())
    }

    fn serve(&self, stream: Stream) -> Result<()> {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line)?;
        let started = Instant::now();
        let mut done = None;
        let reply = match serde_json::from_str::<Request>(&line) {
            Ok(r) if r.protocol == PROTOCOL && !self.is_replaced() => {
                *held(&self.last_question) = Instant::now();
                match self.answer(&r.args) {
                    Ok(answer) => {
                        let reply = Reply::Answer(answer.text.clone());
                        done = Some((r.args, answer, started.elapsed()));
                        reply
                    }
                    // The asking process tries for itself, and reports the error if it is a real one.
                    Err(_) => Reply::AskElsewhere,
                }
            }
            _ => Reply::AskElsewhere,
        };
        let line = serde_json::to_string(&reply)? + "\n";
        stream.get_mut().write_all(line.as_bytes())?;
        stream.get_mut().flush()?;
        drop(stream);
        if let Some((args, answer, took)) = done {
            self.count(&args, &answer, took)?;
        }
        Ok(())
    }

    /// Follows changes between questions, so that a question usually finds everything done.
    fn keep_fresh(&self) -> Result<()> {
        let mut checked = Instant::now();
        let mut scanned = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(150));
            let idle = held(&self.last_question).elapsed();
            if idle > IDLE || self.is_replaced() {
                return Ok(());
            }
            // Nobody has asked for a while: the next question does the scan.
            if idle > Duration::from_secs(300) {
                continue;
            }
            let changed = self.changes.load(SeqCst) != held(&self.fresh).seen;
            let due = checked.elapsed() > RESCAN;
            // While files change all the time, once a second is enough: a question looks for itself.
            if changed && scanned.elapsed() > Duration::from_secs(1) || due {
                scanned = Instant::now();
                let (mut db, journal) = self.connections()?;
                self.refresh(&mut db)?;
                if due {
                    background::start_if_due(&self.config, &self.config_path, &db)?;
                    checked = Instant::now();
                }
                held(&self.idle_connections).push((db, journal));
            }
        }
    }
}

/// Runs until nobody has asked for half an hour, or the program or its config is replaced.
pub fn serve(config: Config, config_path: &Path) -> Result<()> {
    let Some(_lock) = lock(&config) else {
        return Ok(()); // there is one already
    };
    crate::update::now_and_then(&config);
    let changes = Arc::new(AtomicU64::new(0));
    let places = Arc::new(RwLock::new(Places::new(&config)));
    let watcher = {
        let (changes, places) = (changes.clone(), places.clone());
        let config = Config::load(config_path)?;
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            // An error or a lost event means that anything may have changed.
            let matters = event.map_or(true, |e| {
                let places = places.read().unwrap_or_else(|e| e.into_inner());
                e.need_rescan() || e.paths.iter().any(|p| places.matters(&config, p))
            });
            if matters {
                changes.fetch_add(1, SeqCst);
            }
        })?
    };
    let listener = ListenerOptions::new()
        .name(name(&config)?)
        // On macOS the name is a file that outlives its server. We hold the lock, so whatever is there is a leftover.
        .try_overwrite(true)
        .create_sync()?;
    let born = [std::env::current_exe()?, config_path.to_path_buf()]
        .map(|p| (p.clone(), modified(&p)))
        .to_vec();
    let server = Arc::new(Server {
        config,
        config_path: config_path.to_path_buf(),
        changes,
        missed: AtomicU64::new(0),
        scans: AtomicU64::new(0),
        places,
        fresh: Mutex::new(Fresh {
            seen: 0,
            scanned: None,
            warnings: vec![],
            watcher,
            watching: BTreeMap::new(),
        }),
        idle_connections: Mutex::new(vec![]),
        usage: Mutex::new(None),
        last_question: Mutex::new(Instant::now()),
        born,
    });
    let accepting = server.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let server = accepting.clone();
            std::thread::spawn(move || {
                // Whoever asked is gone; there is nobody to tell.
                let _ = server.serve(stream);
            });
        }
    });
    let ended = server.keep_fresh();
    // Let answers that are being written get out.
    std::thread::sleep(Duration::from_millis(300));
    ended
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_that_can_change_an_answer_matter() {
        let config: Config = toml::from_str(
            "database='x'\nskip_dirs=['target','_*']\n[[root]]\npath='C:/w/_wt/Next/src'\nname='a'\next=['rs','md']",
        )
        .unwrap();
        let places = Places {
            indexed: vec![normal(Path::new("C:\\w\\_wt\\Next\\src\\"))],
            git: vec!["c:/w/main/.git".into()],
        };
        let matters = |p: &str| places.matters(&config, Path::new(p));
        for yes in [
            "C:\\w\\_wt\\next\\src\\a.rs",
            "C:/w/_wt/Next/src/deep/dir",
            "C:/w/_wt/Next/src",
            "C:/w/_wt/Next",
            "C:/w/main/.git/worktrees/x/index",
            "C:/w/main/.git/worktrees/x/logs/HEAD",
            "C:/w/main/.git/worktrees/x",
            "C:/w/main/.git/logs/HEAD",
        ] {
            assert!(matters(yes), "{yes}");
        }
        for no in [
            "C:/w/_wt/Next/src/target/a.rs",
            "C:/w/_wt/Next/src/a.png",
            "C:/w/_wt/Next/srcs/a.rs",
            "C:/w/_wt/Other/a.rs",
            "C:/w/main/.git/objects/ab/cdef",
            "C:/w/main/.git/index.lock",
        ] {
            assert!(!matters(no), "{no}");
        }
    }
}
