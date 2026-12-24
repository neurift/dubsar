//! Which check ran on which version of the code, and whether the code is still the same. Only what dubsar ran itself
//! counts as proof; anything else is kept as somebody's report.
use crate::branches::git;
use crate::journal;
use crate::text;
use anyhow::{Context, Result, bail};
use regex::Regex;
use rusqlite::{Connection, Row, params};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Larger files that git does not know are compared by size and time instead of content.
const MAX_HASHED: u64 = 50_000_000;

/// The content of a directory, as git sees it: a commit, plus the files that differ from it.
#[derive(PartialEq, Clone)]
struct State {
    head: String,
    /// path -> content id, `-` if deleted
    dirty: BTreeMap<String, String>,
}

impl State {
    fn read(tree: &Path, scope: &str) -> Option<State> {
        let head = git(tree, &["rev-parse", "HEAD"])?.trim().to_string();
        let scope = if scope.is_empty() { "." } else { scope };
        let status = git(
            tree,
            &[
                "status",
                "--porcelain",
                "-z",
                "-uall",
                "--no-renames",
                "--",
                scope,
            ],
        )?;
        let mut dirty = BTreeMap::new();
        let mut hashed = vec![];
        for path in status.split('\0').filter_map(|s| s.get(3..)) {
            match tree.join(path).metadata() {
                Ok(m) if m.is_file() && m.len() <= MAX_HASHED => hashed.push(path),
                Ok(m) => {
                    dirty.insert(
                        path.to_string(),
                        format!("{}:{:?}", m.len(), m.modified().ok()),
                    );
                }
                Err(_) => {
                    dirty.insert(path.to_string(), "-".to_string());
                }
            }
        }
        for part in hashed.chunks(100) {
            let mut args = vec!["hash-object", "--"];
            args.extend(part);
            let ids = git(tree, &args)?;
            dirty.extend(
                part.iter()
                    .zip(ids.lines())
                    .map(|(p, id)| (p.to_string(), id.to_string())),
            );
        }
        Some(State { head, dirty })
    }

    /// Content ids of `paths` in this state.
    fn ids(&self, tree: &Path, paths: &BTreeSet<&str>) -> Option<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        let committed: Vec<&str> = paths
            .iter()
            .copied()
            .filter(|p| !self.dirty.contains_key(*p))
            .collect();
        for part in committed.chunks(100) {
            let mut args = vec!["ls-tree", "-z", &self.head, "--"];
            args.extend(part);
            for line in git(tree, &args)?.split('\0') {
                if let Some((info, path)) = line.split_once('\t') {
                    let id = info.rsplit(' ').next().unwrap_or("");
                    out.insert(path.to_string(), id.to_string());
                }
            }
        }
        out.extend(self.dirty.clone());
        Some(out)
    }

    /// Files whose content differs between the two states; committing something does not change it.
    fn changed(&self, now: &State, tree: &Path, scope: &str) -> Option<Vec<String>> {
        if self == now {
            return Some(vec![]);
        }
        let scope = if scope.is_empty() { "." } else { scope };
        let between = if self.head == now.head {
            String::new()
        } else {
            git(
                tree,
                &[
                    "diff",
                    "--name-only",
                    "--no-renames",
                    &self.head,
                    &now.head,
                    "--",
                    scope,
                ],
            )?
        };
        let paths: BTreeSet<&str> = between
            .lines()
            .chain(self.dirty.keys().map(String::as_str))
            .chain(now.dirty.keys().map(String::as_str))
            .collect();
        let (old, new) = (self.ids(tree, &paths)?, now.ids(tree, &paths)?);
        let id =
            |ids: &BTreeMap<String, String>, p: &str| ids.get(p).filter(|x| *x != "-").cloned();
        Some(
            paths
                .into_iter()
                .filter(|p| id(&old, p) != id(&new, p))
                .map(String::from)
                .collect(),
        )
    }
}

/// (top of the git tree, directory inside it)
fn place(dir: &Path) -> Option<(String, String)> {
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    let prefix = git(dir, &["rev-parse", "--show-prefix"])?;
    Some((
        top.trim().to_string(),
        prefix.trim().trim_end_matches('/').to_string(),
    ))
}

/// The end of what a command wrote, filled while it runs.
type Kept = Arc<Mutex<Vec<u8>>>;

/// Copies a stream to ours while keeping its end. The receiver hears when the stream ends.
fn copy(
    mut from: impl Read + Send + 'static,
    mut to: impl std::io::Write + Send + 'static,
) -> (Kept, mpsc::Receiver<()>) {
    const KEEP: usize = 4_000_000;
    let kept = Kept::default();
    let (ended, end) = mpsc::channel();
    let filled = kept.clone();
    std::thread::spawn(move || {
        let mut buffer = [0; 8192];
        while let Ok(n @ 1..) = from.read(&mut buffer) {
            // whoever reads our output may be gone; the command still has to finish
            let _ = to.write_all(&buffer[..n]).and_then(|()| to.flush());
            let mut kept = filled.lock().unwrap_or_else(|e| e.into_inner());
            kept.extend_from_slice(&buffer[..n]);
            let extra = kept.len().saturating_sub(KEEP);
            if extra > KEEP {
                kept.drain(..extra);
            }
        }
        let _ = ended.send(());
    });
    (kept, end)
}

/// How it went: the totals of all test programs, and the lines that name a failure.
fn result_lines(output: &str) -> String {
    static CARGO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored")
            .expect("valid pattern")
    });
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let (mut programs, mut sums) = (0, [0_u64; 3]);
    for m in lines.iter().filter_map(|l| CARGO.captures(l)) {
        programs += 1;
        for (sum, n) in sums.iter_mut().zip(m.iter().skip(1).flatten()) {
            *sum += n.as_str().parse::<u64>().unwrap_or(0);
        }
    }
    let failure =
        |l: &&&str| l.starts_with("error") || l.starts_with("test ") && l.ends_with("FAILED");
    let mut out: Vec<String> = vec![];
    if programs > 0 {
        let [passed, failed, ignored] = sums;
        out.push(format!(
            "{passed} passed, {failed} failed, {ignored} ignored in {programs} test programs"
        ));
        out.extend(lines.iter().filter(failure).take(5).map(|l| l.to_string()));
    } else {
        let telling = |l: &&&str| failure(l) || l.contains(" passed") || l.contains(" failed");
        let mut chosen: Vec<&&str> = lines.iter().filter(telling).collect();
        if chosen.is_empty() {
            chosen = lines.iter().collect();
        }
        let from = chosen.len().saturating_sub(3);
        out.extend(chosen[from..].iter().map(|l| l.to_string()));
    }
    let short = |l: &String| l.chars().take(200).collect::<String>();
    out.iter().map(short).collect::<Vec<_>>().join("\n")
}

pub struct New<'a> {
    pub agent: &'a str,
    pub label: &'a str,
    pub dir: &'a Path,
}

/// Runs a command and remembers how it went and on what code. Returns its exit code.
pub fn record(journal: &Connection, new: &New, command: &[String]) -> Result<i32> {
    let (program, args) = command
        .split_first()
        .context("nothing to run: record -- command arguments")?;
    let place = place(new.dir);
    let state = || {
        let (tree, scope) = place.as_ref()?;
        State::read(Path::new(tree), scope)
    };
    let before = state();
    let started = Instant::now();
    let mut child = Command::new(program)
        .args(args)
        .current_dir(new.dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot start `{program}`"))?;
    let streams = [
        child.stderr.take().map(|e| copy(e, std::io::stderr())),
        child.stdout.take().map(|o| copy(o, std::io::stdout())),
    ];
    let code = child.wait()?.code().unwrap_or(-1);
    let mut text = vec![];
    for (kept, end) in streams.into_iter().flatten() {
        // A process the command left behind may keep the stream open for ever; the command itself is done.
        let _ = end.recv_timeout(Duration::from_secs(1));
        text.extend_from_slice(&kept.lock().unwrap_or_else(|e| e.into_inner()));
        text.push(b'\n');
    }
    let seconds = started.elapsed().as_secs();
    let after = state();
    let result = result_lines(&String::from_utf8_lossy(&text));
    let command = command.join(" ");
    let (tree, scope) = place.unwrap_or_default();
    let known = before.clone().unwrap_or(State {
        head: String::new(),
        dirty: BTreeMap::new(),
    });
    journal.execute(
        "INSERT INTO proof(agent,label,command,tree,scope,head,dirty,exit_code,seconds,time,disturbed,result)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            new.agent,
            if new.label.is_empty() { &command } else { new.label },
            command,
            tree,
            scope,
            known.head,
            serde_json::to_string(&known.dirty)?,
            code,
            seconds as i64,
            journal::now(),
            before != after,
            result
        ],
    )?;
    let mut note = String::new();
    if tree.is_empty() {
        note.push_str("; not in a git tree, so it cannot be told later whether it still holds");
    } else if before != after {
        note.push_str("; files changed while it ran, so it proves nothing");
    }
    writeln!(
        std::io::stderr(),
        "dubsar: recorded, {} in {seconds} s{note}",
        if code == 0 {
            "passed".to_string()
        } else {
            format!("failed with exit code {code}")
        }
    )?;
    Ok(code)
}

/// Something that happened elsewhere, e.g. on another machine. Kept, but never called proof.
pub fn report(journal: &Connection, agent: &str, text: &str, commit: &str) -> Result<()> {
    if agent.is_empty() {
        bail!("who are you? pass --as NAME or set DUBSAR_AGENT");
    }
    journal.execute(
        "INSERT INTO proof(agent,label,command,tree,scope,head,dirty,exit_code,seconds,time,disturbed,result)
         VALUES(?1,?2,'','','',?3,'{}',NULL,0,?4,0,'')",
        params![agent, text, commit, journal::now()],
    )?;
    Ok(())
}

struct Proof {
    agent: String,
    label: String,
    command: String,
    tree: String,
    scope: String,
    state: State,
    exit_code: Option<i64>,
    seconds: i64,
    time: i64,
    disturbed: bool,
    result: String,
}

fn read(r: &Row) -> rusqlite::Result<Proof> {
    let dirty: String = r.get(6)?;
    Ok(Proof {
        agent: r.get(0)?,
        label: r.get(1)?,
        command: r.get(2)?,
        tree: r.get(3)?,
        scope: r.get(4)?,
        state: State {
            head: r.get(5)?,
            dirty: serde_json::from_str(&dirty).unwrap_or_default(),
        },
        exit_code: r.get(7)?,
        seconds: r.get(8)?,
        time: r.get(9)?,
        disturbed: r.get(10)?,
        result: r.get(11)?,
    })
}

/// Does the code still look as it did when this ran?
fn verdict(p: &Proof) -> String {
    let tree = Path::new(&p.tree);
    if p.disturbed {
        return "PROVES NOTHING, files changed while it ran".to_string();
    }
    if p.tree.is_empty() || p.state.head.is_empty() {
        return "UNKNOWN whether it still holds, it ran outside git".to_string();
    }
    if !tree.is_dir() {
        return "UNKNOWN whether it still holds, its worktree is gone".to_string();
    }
    let changed = State::read(tree, &p.scope).and_then(|now| p.state.changed(&now, tree, &p.scope));
    match changed.as_deref() {
        None => "UNKNOWN whether it still holds, git could not compare".to_string(),
        Some([]) => "HOLDS, the code is the same now".to_string(),
        Some(files) => {
            let names: Vec<&str> = files
                .iter()
                .take(3)
                .map(|f| f.rsplit('/').next().unwrap_or(f))
                .collect();
            let more = if files.len() > 3 { ", …" } else { "" };
            format!(
                "STALE, {} files changed since: {}{more}",
                files.len(),
                names.join(", ")
            )
        }
    }
}

fn all(journal: &Connection) -> Result<Vec<Proof>> {
    Ok(journal
        .prepare(
            "SELECT agent,label,command,tree,scope,head,dirty,exit_code,seconds,time,disturbed,result FROM proof ORDER BY id DESC",
        )?
        .query_map([], read)?
        .collect::<Result<_, _>>()?)
}

/// The latest run of each check, for programs.
pub fn latest(journal: &Connection, max: usize) -> Result<Vec<serde_json::Value>> {
    let mut seen = BTreeSet::new();
    let proofs = all(journal)?;
    Ok(proofs
        .iter()
        .filter(|p| seen.insert((&p.label, &p.tree, &p.scope)))
        .take(max)
        .map(|p| {
            serde_json::json!({
                "agent": p.agent, "label": p.label, "command": p.command, "tree": p.tree, "scope": p.scope,
                "head": p.state.head.get(..9).unwrap_or(&p.state.head), "exit_code": p.exit_code, "seconds": p.seconds,
                "time": p.time, "result": p.result,
                "verdict": p.exit_code.map(|_| verdict(p)),
            })
        })
        .collect())
}

/// The latest run of each check whose name, command or result contains every word.
pub fn list(journal: &Connection, out: &mut String, words: &str, max: usize) -> Result<()> {
    let words: Vec<String> = words.split_whitespace().map(text::fold).collect();
    let proofs = all(journal)?;
    let mut seen = BTreeSet::new();
    let mut shown = 0;
    for p in &proofs {
        let all = text::fold(&format!(
            "{} {} {} {}",
            p.label, p.command, p.tree, p.result
        ));
        if !words.iter().all(|w| all.contains(w.as_str()))
            || !seen.insert((&p.label, &p.tree, &p.scope))
        {
            continue;
        }
        if shown == max {
            writeln!(out, "(more, use -n)")?;
            break;
        }
        shown += 1;
        let when = journal::age(p.time);
        let head = p.state.head.get(..9).unwrap_or(&p.state.head);
        let Some(code) = p.exit_code else {
            let on = if head.is_empty() {
                String::new()
            } else {
                format!(", on {head}")
            };
            writeln!(
                out,
                "REPORTED by agent \"{}\", {when}{on}, not checked by dubsar: {}",
                p.agent, p.label
            )?;
            continue;
        };
        let outcome = if code == 0 {
            "PASSED".to_string()
        } else {
            format!("FAILED (exit code {code})")
        };
        let edits = match p.state.dirty.len() {
            0 => String::new(),
            n => format!(" + {n} uncommitted files"),
        };
        writeln!(
            out,
            "{outcome}, {when}, {} s; {}\n    {} [{}/{} at {head}{edits}]",
            p.seconds,
            verdict(p),
            p.label,
            p.tree,
            p.scope
        )?;
        for line in p.result.lines() {
            writeln!(out, "    > {line}")?;
        }
    }
    if shown == 0 {
        writeln!(out, "nothing recorded; run a check with: record -- command")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::result_lines;

    #[test]
    fn totals_of_all_test_programs() {
        let out = "running 3 tests\ntest a ... ok\ntest result: ok. 120 passed; 0 failed; 2 ignored; 0 measured\ntest b::c ... FAILED\ntest result: FAILED. 7 passed; 1 failed; 0 ignored; 0 measured\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured\nerror: test failed\n";
        assert_eq!(
            result_lines(out),
            "127 passed, 1 failed, 2 ignored in 3 test programs\ntest b::c ... FAILED\nerror: test failed"
        );
        assert_eq!(result_lines("a\n5 passed in 0.1s\n"), "5 passed in 0.1s");
        assert_eq!(result_lines("x\ny\n"), "x\ny");
    }
}
