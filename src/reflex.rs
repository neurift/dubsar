//! Reflex: small commands that only look, answered without a shell. A reflex does not wait for the brain; these do not
//! wait for a terminal to start, and several of them fit into one call.
//!
//! It must never become a way around the permissions an agent has in its shell, so everything here is a list of what is
//! allowed: no shell, no pipes, no programs but git, of git only what cannot write, and files only below the
//! directories the config names.
//!
//! It also habituates. A nerve cell stops answering to what stays the same; an agent that repeats a command within a
//! few minutes is told what changed since, not everything again.
use crate::answer::Args;
use crate::config::Config;
use crate::{branches, journal, usage};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension, params};
use std::fmt::Write;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

const MOST_COMMANDS: usize = 12;
const LINES: usize = 60;
const LINE_LENGTH: usize = 400;
/// So long after the last full answer everything is said again: by then an agent may have forgotten it.
const REMEMBERS: i64 = 20 * 60;
/// Shorter answers are always given in full.
const WORTH_IT: usize = 300;
const PATIENCE: Duration = Duration::from_secs(10);
/// More than this of one file or one answer is never held in memory.
const MOST_BYTES: u64 = 4_000_000;

pub const ALLOWED: &str = "ls, find DIR PATTERN, head, tail, cat, wc, du, stat, pwd, and git: status, log, diff, show, blame, \
branch, tag, worktree list, stash list, rev-parse, rev-list, ls-files, ls-tree, merge-base, describe, shortlog, cherry";

/// Names whose content is nobody's business, in any project. `*` stands for anything.
const PRIVATE: &[&str] = &[
    ".env*",
    ".git",
    ".ssh",
    ".aws",
    ".gnupg",
    ".claude",
    ".netrc",
    ".npmrc",
    ".pypirc",
    "id_rsa*",
    "id_ed25519*",
    "*.key",
    "*.pem",
    "*.pfx",
    "*.p12",
    "*.kdbx",
    "*token*",
    "*secret*",
    "*credential*",
    "*password*",
    "*passwd*",
];

/// Options that only choose what git prints. With `=` in the list, a value may follow.
const GIT_OPTIONS: &[&str] = &[
    "-p",
    "-s",
    "-b",
    "-sb",
    "-w",
    "-i",
    "-n",
    "-S",
    "-G",
    "-L",
    "-r",
    "-t",
    "-e",
    "-v",
    "-uno",
    "-uall",
    "-M",
    "-1",
    "--",
    "--oneline",
    "--stat",
    "--shortstat",
    "--numstat",
    "--name-only",
    "--name-status",
    "--short",
    "--short=",
    "--branch",
    "--porcelain",
    "--porcelain=",
    "--graph",
    "--all",
    "--format=",
    "--pretty=",
    "--since=",
    "--until=",
    "--after=",
    "--before=",
    "--author=",
    "--grep=",
    "--cached",
    "--staged",
    "--no-merges",
    "--merges",
    "--first-parent",
    "--follow",
    "--diff-filter=",
    "--reverse",
    "--date=",
    "--decorate",
    "--word-diff",
    "--left-right",
    "--cherry-pick",
    "--unified=",
    "--max-count=",
    "--no-patch",
    "--patch",
    "--show-toplevel",
    "--abbrev-ref",
    "--verify",
    "--count",
    "--others",
    "--exclude-standard",
    "--modified",
    "--deleted",
    "--is-ancestor",
    "--tags",
    "--always",
    "--abbrev=",
    "--branches",
    "--ignore-all-space",
    "--summary",
    "--numbered",
    "--email",
];
/// `branch` and `tag` create what they are given, unless one of these says that it is a question.
const GIT_LIST_OPTIONS: &[&str] = &[
    "-a",
    "-r",
    "-v",
    "-vv",
    "--all",
    "--remotes",
    "--show-current",
    "--format=",
    "--sort=",
];
const GIT_LISTS: &[&str] = &[
    "--list",
    "--contains",
    "--merged",
    "--no-merged",
    "--points-at",
];

/// `*` and `?`, without regard to case.
fn fits(pattern: &str, name: &str) -> bool {
    fn go(p: &[char], n: &[char]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some(('*', rest)) => (0..=n.len()).any(|i| go(rest, &n[i..])),
            Some((c, rest)) => n
                .split_first()
                .is_some_and(|(d, more)| (*c == '?' || c == d) && go(rest, more)),
        }
    }
    // `a**b` means the same as `a*b` and takes far longer
    let mut p: Vec<char> = pattern.to_lowercase().chars().collect();
    p.dedup_by(|a, b| *a == '*' && *b == '*');
    let n: Vec<char> = name.to_lowercase().chars().collect();
    go(&p, &n)
}

/// The words of a command line. Only quotes mean anything; what a shell would do something with is refused.
fn split(line: &str) -> Result<Vec<String>> {
    let (mut out, mut word, mut quote, mut open) = (vec![], String::new(), None, false);
    for c in line.chars() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => word.push(c),
            (None, '"' | '\'') => (quote, open) = (Some(c), true),
            (None, '|' | '>' | '<' | '&' | ';' | '`' | '$' | '\n') => {
                bail!("`{c}` needs a shell, and this is none; give each command on its own")
            }
            (None, c) if c.is_whitespace() => {
                if open || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                open = false;
            }
            (None, _) => word.push(c),
        }
    }
    if quote.is_some() {
        bail!("a quote is not closed");
    }
    if open || !word.is_empty() {
        out.push(word);
    }
    Ok(out)
}

struct Reflex<'a> {
    config: &'a Config,
    /// Where relative paths start.
    dir: PathBuf,
    max: usize,
    until: Instant,
}

fn plain(path: &Path) -> String {
    let shown = path.to_string_lossy().replace('\\', "/");
    shown.strip_prefix("//?/").unwrap_or(&shown).to_string()
}

fn is_private(config: &Config, name: &str) -> bool {
    let own = config.reflex.private.iter().map(String::as_str);
    PRIVATE.iter().copied().chain(own).any(|p| fits(p, name))
}

/// The real place behind `path`, if it is below a directory the config names and nothing on the way is private.
fn allowed(config: &Config, path: &Path) -> Result<PathBuf> {
    let real = path
        .canonicalize()
        .with_context(|| format!("no such file or directory: {}", plain(path)))?;
    let below = |dirs: &mut dyn Iterator<Item = PathBuf>| {
        dirs.filter_map(|d| d.canonicalize().ok())
            .filter(|d| real.starts_with(d))
            .max_by_key(|d| d.components().count())
    };
    let named = config.root.iter().map(|r| r.path.clone());
    let named = named.chain(config.repo.iter().map(|r| r.path.clone()));
    let home = below(&mut named.chain(config.reflex.dirs.iter().cloned())).or_else(|| {
        let trees = config.repo.iter().flat_map(|r| branches::active(r).1);
        below(&mut trees.map(|t| t.path))
    });
    let Some(home) = home else {
        bail!(
            "{} is outside the directories of this project; `dirs` under [reflex] in the config can add it",
            plain(&real)
        );
    };
    // What the config names itself is meant to be read, wherever it is.
    for part in real.strip_prefix(&home)?.components() {
        if let Component::Normal(name) = part
            && is_private(config, &name.to_string_lossy())
        {
            bail!("{} is private", plain(&real));
        }
    }
    Ok(real)
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

fn age(meta: &fs::Metadata) -> String {
    let time = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    time.map_or(String::new(), |t| journal::age(t.as_secs() as i64))
}

/// The text of a file, or of its beginning or end if it is long. PowerShell writes logs in UTF-16.
fn text(path: &Path, from_end: bool) -> Result<(String, bool)> {
    let mut file = File::open(path)?;
    let long = file.metadata()?.len() > MOST_BYTES;
    let mut mark = [0; 2];
    let wide = file.read(&mut mark)? == 2 && mark == [0xff, 0xfe];
    let start = match (long && from_end, wide) {
        (true, _) => (file.metadata()?.len() - MOST_BYTES) & !1,
        (false, true) => 2,
        (false, false) => 0,
    };
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![];
    file.take(MOST_BYTES).read_to_end(&mut bytes)?;
    if wide {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        return Ok((String::from_utf16_lossy(&units), long));
    }
    if bytes.iter().take(8000).any(|b| *b == 0) {
        bail!("{} is not a text file", plain(path));
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), long))
}

struct Entry {
    name: String,
    path: PathBuf,
    meta: fs::Metadata,
}

/// What is directly in a directory. Links are listed and never followed.
fn entries(dir: &Path) -> Vec<Entry> {
    let read = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut out: Vec<Entry> = read
        .filter_map(|e| {
            Some(Entry {
                name: e.file_name().to_string_lossy().into_owned(),
                path: e.path(),
                meta: e.metadata().ok()?,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

impl Reflex<'_> {
    fn path(&self, given: &str) -> Result<PathBuf> {
        allowed(self.config, &self.dir.join(given))
    }

    fn late(&self) -> bool {
        Instant::now() > self.until
    }

    fn ls(&self, words: &[String]) -> Result<Vec<String>> {
        let (options, paths): (Vec<&String>, Vec<&String>) =
            words.iter().partition(|w| w.starts_with('-'));
        let letters: String = options.iter().flat_map(|o| o.chars().skip(1)).collect();
        if let Some(c) = letters.chars().find(|c| !"lahtr1".contains(*c)) {
            bail!("ls knows -l, -a, -t and -r, not `{c}`");
        }
        let here = ".".to_string();
        let paths = if paths.is_empty() { vec![&here] } else { paths };
        let mut out = vec![];
        for given in &paths {
            let slashed = given.replace('\\', "/");
            let (dir, pattern) = match slashed.rsplit_once('/') {
                Some((dir, last)) if last.contains(['*', '?']) => {
                    (dir.to_string(), last.to_string())
                }
                None if slashed.contains(['*', '?']) => (here.clone(), slashed),
                _ => (slashed, "*".to_string()),
            };
            let path = self.path(&dir)?;
            if paths.len() > 1 {
                out.push(format!("{given}:"));
            }
            let mut list = if path.is_dir() {
                entries(&path)
            } else {
                vec![Entry {
                    name: dir,
                    meta: path.metadata()?,
                    path,
                }]
            };
            list.retain(|e| {
                fits(&pattern, &e.name) && (letters.contains('a') || !e.name.starts_with('.'))
            });
            if letters.contains('t') {
                list.sort_by_key(|e| std::cmp::Reverse(e.meta.modified().ok()));
            }
            if letters.contains('r') {
                list.reverse();
            }
            out.extend(list.iter().map(|e| {
                let slash = if e.meta.is_dir() { "/" } else { "" };
                if letters.contains('l') {
                    let size = if e.meta.is_dir() {
                        String::new()
                    } else {
                        size(e.meta.len())
                    };
                    format!("{size:>9}  {:<14}  {}{slash}", age(&e.meta), e.name)
                } else {
                    format!("{}{slash}", e.name)
                }
            }));
        }
        Ok(out)
    }

    fn find(&self, words: &[String]) -> Result<Vec<String>> {
        let (mut given, mut kind, mut words) = (vec![], None, words.iter());
        while let Some(w) = words.next() {
            match w.as_str() {
                "-name" | "-iname" => given.extend(words.next()),
                "-type" => kind = words.next().map(|k| k == "d"),
                w if w.starts_with('-') => bail!("find knows -name and -type, not `{w}`"),
                _ => given.push(w),
            }
        }
        let [dir, pattern] = given[..] else {
            bail!("write it as: find DIR PATTERN, for example: find src \"*.rs\"");
        };
        let top = self.path(dir)?;
        let (mut out, mut waiting) = (vec![], vec![top.clone()]);
        while let Some(dir) = waiting.pop() {
            if self.late() {
                out.push("(stopped after 10 s, there may be more)".into());
                break;
            }
            for e in entries(&dir) {
                if fits(pattern, &e.name) && kind.is_none_or(|d| d == e.meta.is_dir()) {
                    let shown = e.path.strip_prefix(&top).unwrap_or(&e.path);
                    let slash = if e.meta.is_dir() { "/" } else { "" };
                    out.push(format!("{}{slash}", plain(shown)));
                }
                if e.meta.is_dir() && e.name != ".git" {
                    waiting.push(e.path);
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Lines from the beginning or the end of files.
    fn part(&self, words: &[String], from_end: bool) -> Result<Vec<String>> {
        let (mut n, mut files, mut words) = (None, vec![], words.iter());
        while let Some(w) = words.next() {
            match w.strip_prefix('-') {
                Some("n") => n = words.next().and_then(|x| x.parse::<usize>().ok()),
                Some(x) => {
                    let x = x.strip_prefix('n').unwrap_or(x);
                    n = Some(x.parse().with_context(|| format!("unknown option `{w}`"))?);
                }
                None => files.push(w),
            }
        }
        if files.is_empty() {
            bail!("which file?");
        }
        let n = n.unwrap_or(self.max);
        let mut out = vec![];
        for given in &files {
            let path = self.path(given)?;
            if path.is_dir() {
                bail!("{given} is a directory");
            }
            let (text, long) = text(&path, from_end)?;
            if files.len() > 1 {
                out.push(format!("{given}:"));
            }
            let lines: Vec<&str> = text.lines().collect();
            let from = if from_end {
                lines.len().saturating_sub(n)
            } else {
                0
            };
            out.extend(lines[from..].iter().take(n).map(|l| l.to_string()));
            let left = lines.len().saturating_sub(n);
            if left > 0 || long {
                let more = if long { " or more" } else { "" };
                let place = if from_end { "before" } else { "after" };
                out.push(format!("({left}{more} lines {place} this)"));
            }
        }
        Ok(out)
    }

    fn wc(&self, words: &[String]) -> Result<Vec<String>> {
        let files = words.iter().filter(|w| *w != "-l");
        files
            .map(|given| {
                let path = self.path(given)?;
                let (mut file, mut lines, mut bytes) = (BufReader::new(File::open(&path)?), 0, 0);
                let mut part = vec![0; 1 << 16];
                loop {
                    let n = file.read(&mut part)?;
                    if n == 0 {
                        break;
                    }
                    if self.late() {
                        bail!("{given} is too large to count in 10 s");
                    }
                    bytes += n as u64;
                    lines += part[..n].iter().filter(|b| **b == b'\n').count();
                }
                Ok(format!("{lines} lines, {}  {given}", size(bytes)))
            })
            .collect()
    }

    /// Bytes and files below a directory.
    fn weigh(&self, dir: &Path) -> (u64, u64) {
        if self.late() {
            return (0, 0);
        }
        entries(dir)
            .par_iter()
            .map(|e| {
                if e.meta.is_dir() {
                    self.weigh(&e.path)
                } else {
                    (e.meta.len(), 1)
                }
            })
            .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    }

    fn du(&self, words: &[String]) -> Result<Vec<String>> {
        let given = words
            .iter()
            .find(|w| !w.starts_with('-'))
            .map_or(".", |w| w);
        let top = self.path(given)?;
        let mut parts: Vec<(u64, u64, String)> = entries(&top)
            .par_iter()
            .map(|e| match e.meta.is_dir() {
                true => {
                    let (bytes, files) = self.weigh(&e.path);
                    (bytes, files, format!("{}/", e.name))
                }
                false => (e.meta.len(), 1, e.name.clone()),
            })
            .collect();
        parts.sort_by(|a, b| b.cmp(a));
        let (bytes, files) = parts.iter().fold((0, 0), |s, p| (s.0 + p.0, s.1 + p.1));
        let late = if self.late() {
            " (stopped after 10 s, it is more)"
        } else {
            ""
        };
        let mut out = vec![format!("{:>9}  {files} files in all{late}", size(bytes))];
        out.extend(
            parts
                .iter()
                .map(|(b, n, name)| format!("{:>9}  {n} files  {name}", size(*b))),
        );
        Ok(out)
    }

    fn stat(&self, words: &[String]) -> Result<Vec<String>> {
        words
            .iter()
            .map(|given| {
                let path = self.path(given)?;
                let meta = path.metadata()?;
                let kind = if meta.is_dir() {
                    "directory".into()
                } else {
                    size(meta.len())
                };
                Ok(format!("{kind}, changed {}  {}", age(&meta), plain(&path)))
            })
            .collect()
    }

    fn git(&self, words: &[String]) -> Result<Vec<String>> {
        let dir = allowed(self.config, &self.dir)?;
        let Some((sub, rest)) = words.split_first() else {
            bail!("git what?");
        };
        let lists = matches!(sub.as_str(), "branch" | "tag");
        let options = match sub.as_str() {
            "status" | "log" | "diff" | "show" | "blame" | "rev-parse" | "rev-list"
            | "ls-files" | "ls-tree" | "merge-base" | "describe" | "shortlog" | "cherry" => {
                GIT_OPTIONS
            }
            "worktree" | "stash" if rest.first().is_some_and(|w| w == "list") => GIT_OPTIONS,
            "branch" | "tag" => GIT_LIST_OPTIONS,
            _ => bail!("`git {sub}` is not in the list; use your shell. Here: {ALLOWED}"),
        };
        let asks = rest
            .iter()
            .any(|w| GIT_LISTS.contains(&w.split('=').next().unwrap_or(w)));
        let mut only_paths = false;
        for w in rest {
            let known = match w.split_once('=') {
                Some((name, _)) => {
                    options.contains(&format!("{name}=").as_str())
                        || lists && GIT_LISTS.contains(&name)
                }
                None => options.contains(&w.as_str()) || lists && GIT_LISTS.contains(&w.as_str()),
            };
            let number = w
                .strip_prefix("-n")
                .or(w.strip_prefix("-U"))
                .or(w.strip_prefix('-'));
            let number =
                number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if w.starts_with('-') && !only_paths && !known && !(number && !lists) {
                bail!("`{w}` is not in the list for git {sub}; use your shell for it");
            }
            if !w.starts_with('-') && lists && !asks {
                bail!("`git {sub} {w}` would create something; add --list to search");
            }
            // It runs the program that checks signatures.
            if w.contains("%G") {
                bail!("signatures are not checked here");
            }
            only_paths |= w == "--";
            // Git compares files outside a repository too, if a path leads there.
            let drive = w.as_bytes().get(1) == Some(&b':') && w.as_bytes()[0].is_ascii_alphabetic();
            if w.starts_with(['/', '\\', '~'])
                || drive && w.contains(['/', '\\'])
                || w.split(['/', '\\']).any(|p| p == "..")
            {
                bail!("give paths relative to the directory (`in`), not `{w}`");
            }
            if !w.starts_with("--")
                && w.split(['/', '\\', ':'])
                    .any(|p| is_private(self.config, p))
            {
                bail!("`{w}` is private");
            }
        }
        let mut cmd = Command::new("git");
        cmd.arg("--no-pager");
        for fixed in [
            "core.quotepath=off",
            "core.fsmonitor=false",
            "log.showSignature=false",
            "color.ui=never",
        ] {
            cmd.args(["-c", fixed]);
        }
        cmd.arg(sub);
        if matches!(sub.as_str(), "log" | "diff" | "show") {
            // Both would start a program from the settings.
            cmd.args(["--no-ext-diff", "--no-textconv"]);
        }
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_EXTERNAL_DIFF",
        ] {
            cmd.env_remove(name);
        }
        cmd.args(rest);
        let patches = rest.iter().any(|w| {
            ["-p", "--patch", "-S", "-G", "-U", "--unified"]
                .iter()
                .any(|o| w.starts_with(o))
        });
        let follows_lines = rest.iter().any(|w| w.starts_with("-L"));
        if matches!(sub.as_str(), "diff" | "show") || sub == "log" && patches && !follows_lines {
            // `git show COMMIT` prints whatever that commit changed.
            let named = rest
                .iter()
                .take_while(|w| *w != "--")
                .filter(|w| !w.starts_with('-'));
            for w in named.clone().filter(|w| !w.contains(':')) {
                if branches::git(&dir, &["cat-file", "-t", w]).is_some_and(|t| t.trim() == "blob") {
                    bail!("`{w}` is content without a name; give commit:path");
                }
            }
            if sub != "show" || !named.clone().any(|w| w.contains(':')) {
                let own = self.config.reflex.private.iter().map(String::as_str);
                for p in PRIVATE.iter().copied().chain(own) {
                    cmd.arg(format!(":(top,exclude,icase,glob)**/{p}"));
                    cmd.arg(format!(":(top,exclude,icase,glob)**/{p}/**"));
                }
            }
        }
        cmd.current_dir(plain(&dir))
            .envs([
                ("GIT_OPTIONAL_LOCKS", "0"),
                ("GIT_TERMINAL_PROMPT", "0"),
                ("GIT_NO_LAZY_FETCH", "1"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // no console window
        self.wait(cmd)
    }

    /// Runs it, but neither for long nor for a flood of text.
    fn wait(&self, mut cmd: Command) -> Result<Vec<String>> {
        let mut child = cmd.spawn().context("cannot start git")?;
        let read = |from: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut bytes = vec![];
                // Ending here closes the pipe, and a program that still writes ends too.
                let _ = from.map(|f| f.take(MOST_BYTES).read_to_end(&mut bytes));
                String::from_utf8_lossy(&bytes).into_owned()
            })
        };
        let out = read(child.stdout.take().map(|s| Box::new(s) as _));
        let err = read(child.stderr.take().map(|s| Box::new(s) as _));
        let mut late = false;
        let done = loop {
            if let Some(done) = child.try_wait()? {
                break done;
            }
            if self.late() {
                late = true;
                let _ = child.kill();
                break child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let text = out.join().unwrap_or_default();
        let mut lines: Vec<String> = text.lines().map(String::from).collect();
        let full = text.len() as u64 >= MOST_BYTES;
        if late {
            lines.push("(stopped after 10 s, there may be more)".into());
        } else if full {
            lines.push("(too much, the rest was not read)".into());
        } else if !done.success() {
            lines.extend(err.join().unwrap_or_default().lines().map(String::from));
            lines.push(format!("(exit code {})", done.code().unwrap_or(-1)));
        }
        Ok(lines)
    }

    fn run(&self, line: &str) -> Result<Vec<String>> {
        let words = split(line)?;
        let Some((program, rest)) = words.split_first() else {
            return Ok(vec![]);
        };
        match program.as_str() {
            "ls" | "dir" => self.ls(rest),
            "find" => self.find(rest),
            "head" | "cat" => self.part(rest, false),
            "tail" => self.part(rest, true),
            "wc" => self.wc(rest),
            "du" => self.du(rest),
            "stat" => self.stat(rest),
            "pwd" => Ok(vec![plain(&self.dir)]),
            "git" => self.git(rest),
            _ => bail!("`{program}` is not in the list; use your shell. Here: {ALLOWED}"),
        }
    }
}

/// Do the lines of this answer mean something without the ones around them?
fn lines_stand_alone(command: &str) -> bool {
    let mut words = command.split_whitespace();
    match words.next() {
        Some("ls" | "dir" | "find" | "tail") => true,
        Some("git") => matches!(
            words.next(),
            Some("status" | "log" | "branch" | "tag" | "worktree" | "stash" | "ls-files")
        ),
        _ => false,
    }
}

/// Lines only in `old` (`- `) and only in `new` (`+ `), in order.
fn changes(old: &[&str], new: &[&str]) -> Vec<String> {
    // common[i][j]: longest common part of old[i..] and new[j..]
    let mut common = vec![vec![0u32; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i][j] = if old[i] == new[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, vec![]);
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            (i, j) = (i + 1, j + 1);
        } else if j == new.len() || i < old.len() && common[i + 1][j] >= common[i][j + 1] {
            out.push(format!("- {}", old[i]));
            i += 1;
        } else {
            out.push(format!("+ {}", new[j]));
            j += 1;
        }
    }
    out
}

/// What to say to an agent that saw `old` at `time` and would now see `new`; `None`: all of it.
fn habituated(command: &str, old: &str, new: &str, time: i64) -> Option<String> {
    let count = new.lines().count();
    if new.len() < WORTH_IT || count > 400 || old.lines().count() > 400 {
        return None;
    }
    let when = journal::age(time);
    if old == new {
        return Some(format!(
            "(the same {count} lines as {when}; `full` repeats them)\n"
        ));
    }
    if !lines_stand_alone(command) {
        return None;
    }
    let mut changed = changes(
        &old.lines().collect::<Vec<_>>(),
        &new.lines().collect::<Vec<_>>(),
    );
    let added = changed.iter().filter(|l| l.starts_with('+')).count();
    let kept = count - added;
    if command.starts_with("tail") {
        // What moved out of sight at the top is not news.
        changed.retain(|l| l.starts_with('+'));
    }
    let text = format!(
        "(changed since {when}, the other {kept} lines are the same; `full` repeats them)\n{}\n",
        changed.join("\n")
    );
    (text.len() * 2 < new.len()).then_some(text)
}

/// Shortens an answer to what is new for this agent, and remembers what it knows now.
fn habituate(
    seen: &Connection,
    args: &Args,
    dir: &str,
    command: &str,
    new: String,
) -> Result<String> {
    let key = params![args.agent, dir, command, args.limit.unwrap_or(LINES) as i64];
    let old: Option<(String, i64)> = seen
        .prepare_cached(
            "SELECT text,time FROM seen WHERE agent=?1 AND dir=?2 AND command=?3 AND lines=?4",
        )?
        .query_row(key, |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let now = journal::now();
    let short = old
        .filter(|(_, time)| !args.full && now - time < REMEMBERS)
        .and_then(|(old, time)| Some((habituated(command, &old, &new, time)?, time)));
    let time = short.as_ref().map_or(now, |s| s.1);
    seen.execute(
        "INSERT OR REPLACE INTO seen(agent,dir,command,lines,text,time) VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            args.agent,
            dir,
            command,
            args.limit.unwrap_or(LINES) as i64,
            new,
            time
        ],
    )?;
    Ok(short.map_or(new, |s| s.0))
}

fn seen(config: &Config) -> Result<Connection> {
    let db = usage::open(config)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS seen(agent TEXT, dir TEXT, command TEXT, lines INTEGER, text TEXT NOT NULL, time INTEGER NOT NULL,
           PRIMARY KEY(agent, dir, command, lines)) WITHOUT ROWID;",
    )?;
    db.execute(
        "DELETE FROM seen WHERE time<?1",
        [journal::now() - REMEMBERS],
    )?;
    Ok(db)
}

/// Answers `run`: every line of the subject is one command; they run at the same time and are answered in order.
pub fn run(config: &Config, args: &Args) -> Result<String> {
    let commands: Vec<&str> = args
        .subject
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if commands.len() > MOST_COMMANDS {
        bail!("at most {MOST_COMMANDS} commands at once");
    }
    let reflex = Reflex {
        config,
        dir: Path::new(&args.dir).join(&args.inside),
        max: args.limit.unwrap_or(LINES),
        until: Instant::now() + PATIENCE,
    };
    let answers: Vec<Result<Vec<String>>> = std::thread::scope(|s| {
        let running: Vec<_> = commands.iter().map(|c| s.spawn(|| reflex.run(c))).collect();
        let ended = running.into_iter().map(|r| r.join());
        ended
            .map(|r| r.unwrap_or_else(|_| bail!("it broke; this is a bug")))
            .collect()
    });
    if let ([_], [Err(e)]) = (&commands[..], &answers[..]) {
        bail!("{e:#}");
    }
    // Only an agent with a name can be known to have seen something. Remembering is not worth failing for.
    let seen = match args.agent.is_empty() {
        true => None,
        false => seen(config).ok(),
    };
    let dir = plain(&reflex.dir);
    let mut out = String::new();
    for (command, answer) in commands.iter().zip(answers) {
        if commands.len() > 1 {
            writeln!(out, "$ {command}")?;
        }
        let lines = match answer {
            Ok(lines) => lines,
            Err(e) => {
                writeln!(out, "REFUSED or failed: {e:#}")?;
                continue;
            }
        };
        let mut text = String::new();
        if lines.is_empty() {
            writeln!(text, "(nothing)")?;
        }
        // `head` and `tail` were asked for a number of lines, and add one that says what is left.
        let own = command.starts_with("head") || command.starts_with("tail");
        let max = if own {
            reflex.max.max(1000)
        } else {
            reflex.max
        };
        for line in lines.iter().take(max) {
            let short: String = line.chars().take(LINE_LENGTH).collect();
            let more = if short.len() < line.len() { " ..." } else { "" };
            writeln!(text, "{short}{more}")?;
        }
        if lines.len() > max {
            writeln!(text, "({} more lines, use limit or -n)", lines.len() - max)?;
        }
        let short = seen
            .as_ref()
            .and_then(|s| habituate(s, args, &dir, command, text.clone()).ok());
        out.push_str(&short.unwrap_or(text));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_is_words_and_nothing_else() {
        assert_eq!(
            split("git log  --grep=\"a b\" 'c d' \"\"").unwrap(),
            ["git", "log", "--grep=a b", "c d", ""]
        );
        assert_eq!(split(r"ls D:\work\src").unwrap(), ["ls", r"D:\work\src"]);
        for bad in [
            "ls | sh",
            "ls > x",
            "ls; rm x",
            "ls && rm x",
            "ls $(rm x)",
            "ls `rm x`",
            "ls \"x",
        ] {
            assert!(split(bad).is_err(), "{bad}");
        }
        assert_eq!(split("git log --grep=\"a|b\"").unwrap()[2], "--grep=a|b");
    }

    #[test]
    fn what_stays_the_same_is_not_repeated() {
        let old: String = (0..30)
            .map(|i| format!(" M src/file_number_{i}.rs\n"))
            .collect();
        let say = |command: &str, new: &str| habituated(command, &old, new, journal::now());
        assert!(
            say("git status", &old)
                .unwrap()
                .contains("the same 30 lines")
        );
        let new = old.replace(" M src/file_number_7.rs\n", "") + "?? new.rs\n";
        let text = say("git status", &new).unwrap();
        assert!(text.contains("the other 29 lines"), "{text}");
        assert!(
            text.ends_with("-  M src/file_number_7.rs\n+ ?? new.rs\n"),
            "{text}"
        );
        // a log that went on: only its new lines
        assert!(!say("tail -n 30 x.log", &new).unwrap().contains("number_7"));
        // lines out of the middle of a file mean nothing alone
        assert!(say("cat x.rs", &new).is_none());
        // almost everything is new, or there is little to save
        assert!(say("git status", &old.replace("src", "lib")).is_none());
        assert!(habituated("git status", "a\n", "a\n", 0).is_none());
    }

    #[test]
    fn wildcards() {
        for (p, n) in [
            ("*", "x"),
            ("*.rs", "A.RS"),
            ("a?c*", "abcd"),
            (".env*", ".env"),
            ("*token*", "my_Token.txt"),
        ] {
            assert!(fits(p, n), "{p} {n}");
        }
        for (p, n) in [("*.rs", "a.rss"), ("a?c", "ac"), ("", "x")] {
            assert!(!fits(p, n), "{p} {n}");
        }
    }
}
