//! A window for people: the index as a living map, what the agents ask, what was checked, and the settings.
//!
//! A small web server that only this computer can reach. Every request except for the empty page needs a key that is
//! new for each start and is handed over in the part of the address browsers never send, so no web page can use it.
//! It ends by itself a few minutes after the window is closed. It cannot change code, and the only command it runs is Claude Code's own one to connect dubsar.
use crate::background::{self, Wait};
use crate::config::Config;
use crate::journal::now;
use crate::{
    connect, exact, index, journal, myelin, parse, proof, search, show, targets, update, usage,
};
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::File;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const PAGE: &str = include_str!("../ui/page.html");
/// Whether this system gets a window of our own.
const NATIVE: bool = cfg!(any(windows, target_os = "macos"));
const IDLE: Duration = Duration::from_secs(5 * 60);
const MAX_BODY: u64 = 64 * 1024;
/// Strongest connections kept per file; more would only be a grey ball.
const LINKS: usize = 7;

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------- starting ----------

fn lock_path(config: &Config) -> PathBuf {
    config.database.with_extension("ui.lock")
}

fn address_path(config: &Config) -> PathBuf {
    config.database.with_extension("ui.address")
}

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

/// The address of the running window server.
fn running(config: &Config) -> Option<String> {
    if lock(config).is_some() {
        return None;
    }
    std::fs::read_to_string(address_path(config))
        .ok()
        .filter(|a| a.starts_with("http://127.0.0.1:"))
}

/// Where the window's server is; it is started if there is none.
pub fn address(config: &Config, config_path: &Path) -> Result<String> {
    if running(config).is_none() {
        let _ = std::fs::remove_file(address_path(config));
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("--config")
            .arg(std::path::absolute(config_path)?)
            .arg("ui-serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(config.database.with_extension("ui.log"))?);
        if let Some(dir) = std::path::absolute(&config.database)?.parent() {
            cmd.current_dir(dir);
        }
        background::detach(&mut cmd, background::Priority::Normal);
        cmd.spawn()?;
    }
    let started = Instant::now();
    loop {
        if let Some(a) = running(config) {
            return Ok(a);
        }
        if started.elapsed() > Duration::from_secs(10) {
            let log = std::fs::read_to_string(config.database.with_extension("ui.log"));
            bail!("the window did not start: {}", log.unwrap_or_default());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Shows the window and does not wait for it.
pub fn open(config: &Config, config_path: &Path, window: bool) -> Result<()> {
    if window && NATIVE {
        return own_process(&[
            "--config",
            &std::path::absolute(config_path)?.to_string_lossy(),
            "ui-window",
        ]);
    }
    let address = address(config, config_path)?;
    if !window || !in_browser(&address) {
        println!("{address}");
    }
    Ok(())
}

/// The same program once more, on its own.
fn own_process(words: &[&str]) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(words)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    background::detach(&mut cmd, background::Priority::Normal);
    cmd.spawn()?;
    Ok(())
}

/// Where there is no window of our own: a bare one of the browser if it can do that, otherwise a tab.
pub fn in_browser(address: &str) -> bool {
    let quiet = |cmd: &mut Command| {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        background::detach(cmd, background::Priority::Normal);
        cmd.spawn().is_ok()
    };
    if cfg!(windows) {
        for (var, path) in [
            ("ProgramFiles(x86)", "Microsoft/Edge/Application/msedge.exe"),
            ("ProgramFiles", "Microsoft/Edge/Application/msedge.exe"),
            ("ProgramFiles", "Google/Chrome/Application/chrome.exe"),
        ] {
            let Some(program) = std::env::var_os(var).map(|d| Path::new(&d).join(path)) else {
                continue;
            };
            if program.is_file() {
                return quiet(
                    Command::new(program)
                        .arg(format!("--app={address}"))
                        .arg("--window-size=1500,940"),
                );
            }
        }
        return quiet(Command::new("rundll32").args(["url.dll,FileProtocolHandler", address]));
    }
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    quiet(Command::new(program).arg(address))
}

// ---------- serving ----------

struct Window {
    config: Mutex<Arc<Config>>,
    config_path: PathBuf,
    key: String,
    port: u16,
    last: Mutex<Instant>,
    /// Links between files, and the state of the index they were read from.
    links: Mutex<(String, Arc<Links>)>,
}

/// (file, file) -> how many names connect them
type Links = Vec<(String, String, i64)>;

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: String,
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
        match (bytes[i], hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
            (b'%', Some(a), Some(b)) => {
                out.push((a * 16 + b) as u8);
                i += 2;
            }
            (b'+', ..) => out.push(b' '),
            (b, ..) => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.take(MAX_BODY + 16 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace();
    let (method, target) = (words.next()?.to_string(), words.next()?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    let length: u64 = headers
        .get("content-length")
        .map_or(Some(0), |l| l.parse().ok())?;
    if length > MAX_BODY {
        return None;
    }
    let mut body = String::new();
    reader.take(length).read_to_string(&mut body).ok()?;
    Some(Request {
        method,
        path: path.to_string(),
        query,
        headers,
        body,
    })
}

fn reply(mut stream: &TcpStream, status: &str, kind: &str, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; base-uri 'none'; form-action 'none'\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

impl Window {
    fn config(&self) -> Arc<Config> {
        held(&self.config).clone()
    }

    /// Another site may point its own name at this address (DNS rebinding), so the name asked for has to be ours.
    fn is_ours(&self, r: &Request) -> bool {
        let own = [
            format!("127.0.0.1:{}", self.port),
            format!("localhost:{}", self.port),
        ];
        let host = r.headers.get("host").is_some_and(|h| own.contains(h));
        let origin = r.headers.get("origin").is_none_or(|o| {
            o.strip_prefix("http://")
                .is_some_and(|o| own.iter().any(|h| h == o))
        });
        host && origin
    }

    fn has_key(&self, r: &Request) -> bool {
        // Compared without stopping at the first difference.
        let given = r.headers.get("x-dubsar-key").map_or("", String::as_str);
        given.len() == self.key.len()
            && given
                .bytes()
                .zip(self.key.bytes())
                .fold(0, |d, (a, b)| d | (a ^ b))
                == 0
    }

    fn handle(&self, stream: &TcpStream) -> std::io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(20)))?;
        let Some(r) = read_request(stream) else {
            return reply(stream, "400 Bad Request", "text/plain", "");
        };
        if !self.is_ours(&r) {
            return reply(stream, "403 Forbidden", "text/plain", "");
        }
        if r.method == "GET" && r.path == "/" {
            return reply(stream, "200 OK", "text/html", PAGE);
        }
        if !self.has_key(&r) {
            return reply(stream, "403 Forbidden", "text/plain", "");
        }
        *held(&self.last) = Instant::now();
        match self.answer(&r) {
            Ok(Some(v)) => reply(stream, "200 OK", "application/json", &v.to_string()),
            Ok(None) => reply(stream, "404 Not Found", "text/plain", ""),
            Err(e) => {
                let e = json!({"error": format!("{e:#}")}).to_string();
                reply(stream, "422 Unprocessable Content", "application/json", &e)
            }
        }
    }

    fn answer(&self, r: &Request) -> Result<Option<Value>> {
        let config = self.config();
        let get = |k: &str| r.query.get(k).map_or("", String::as_str);
        let number = |k: &str| get(k).parse::<i64>().unwrap_or(0);
        Ok(Some(match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/api/map") => self.map(&config)?,
            ("GET", "/api/live") => live(&config, number("after"), number("shift"))?,
            ("GET", "/api/find") => find(&config, get("q"))?,
            ("GET", "/api/file") => self.file(&config, get("path"))?,
            ("GET", "/api/code") => code(&config, get("path"), number("line"))?,
            ("GET", "/api/agents") => agents(&config)?,
            ("GET", "/api/learned") => myelin::all(&journal::open(&config)?)?,
            ("POST", "/api/forget") => {
                let wanted: Value = serde_json::from_str(&r.body)?;
                let word = wanted["word"].as_str().unwrap_or("").trim();
                if word.is_empty() {
                    bail!("which word?");
                }
                let journal = journal::open(&config)?;
                myelin::forget(&journal, &mut String::new(), word)?;
                myelin::all(&journal)?
            }
            ("GET", "/api/checks") => json!(proof::latest(&journal::open(&config)?, 40)?),
            ("GET", "/api/settings") => settings(&config, &self.config_path)?,
            ("POST", "/api/settings") => {
                change(&self.config_path, &serde_json::from_str(&r.body)?)?;
                let new = Arc::new(Config::load(&self.config_path)?);
                *held(&self.config) = new.clone();
                settings(&new, &self.config_path)?
            }
            ("POST", "/api/connect") => {
                let wanted: Value = serde_json::from_str(&r.body)?;
                let id = wanted["id"].as_str().context("which program?")?;
                let on = wanted["on"].as_bool().context("on or off?")?;
                connect::set(&self.config_path, id, on)?;
                settings(&config, &self.config_path)?
            }
            ("POST", "/api/choose") if NATIVE => {
                own_process(&["ui-choose"])?;
                json!({})
            }
            ("POST", "/api/update") => json!({"installed": update::update()?}),
            ("POST", "/api/analyze") => {
                let wanted: Value = serde_json::from_str(&r.body)?;
                let name = wanted["name"].as_str().unwrap_or("");
                if !targets::all(&config).iter().any(|t| t.name == name) {
                    bail!("no project called {name}");
                }
                if background::lock(&config, Wait::No)?.is_none() {
                    bail!("an analysis is running");
                }
                background::start(&config, &self.config_path, name)?;
                json!({"started": name})
            }
            _ => return Ok(None),
        }))
    }

    fn links(&self, db: &Connection) -> Result<Arc<Links>> {
        let state: String = db.query_row(
            "SELECT (SELECT count(*)||' '||coalesce(max(id),0) FROM file)||' '||(SELECT coalesce(max(time),0) FROM analysis)",
            [],
            |r| r.get(0),
        )?;
        // Held while reading, so that two requests do not do the same work.
        let mut links = held(&self.links);
        if links.0 != state {
            *links = (state, Arc::new(read_links(db)?));
        }
        Ok(links.1.clone())
    }

    fn map(&self, config: &Config) -> Result<Value> {
        let db = index::open(&config.database)?;
        let hidden = search::superseded(&db)?;
        let mut asked: HashMap<String, i64> = HashMap::new();
        if let Ok(u) = usage::open(config) {
            for e in usage::events(&u, 0, 5000)? {
                for p in e.paths.into_iter().take(1) {
                    *asked.entry(p).or_default() += 1;
                }
            }
        }
        let walked: HashMap<String, i64> = journal::open(config)?
            .prepare("SELECT path,sum(walks) FROM path GROUP BY path")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut names: Vec<&str> = config.root.iter().map(|r| r.name.as_str()).collect();
        names.sort_by_key(|n| std::cmp::Reverse(n.len()));
        names.dedup();
        let mut groups: Vec<&str> = vec![];
        let mut q = db.prepare("SELECT path,main_path,in_worktree,size,mtime/1000000000 FROM file ORDER BY main_path,path")?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        let (mut files, mut at) = (vec![], HashMap::new());
        for row in rows {
            let (path, main_path, in_worktree, size, time) = row?;
            if !in_worktree && hidden.contains(&main_path) {
                continue;
            }
            let group = names
                .iter()
                .copied()
                .find(|n| {
                    main_path
                        .strip_prefix(n)
                        .is_some_and(|r| r.is_empty() || r.starts_with('/'))
                })
                .unwrap_or("");
            let group = groups.iter().position(|g| *g == group).unwrap_or_else(|| {
                groups.push(group);
                groups.len() - 1
            });
            let walks = walked.get(&main_path).copied().unwrap_or(0);
            // Links to the main copy belong to the newer one that hides it.
            at.insert(main_path, files.len());
            at.insert(path.clone(), files.len());
            let asked = asked.get(&path).copied().unwrap_or(0);
            files.push(json!([
                path,
                group,
                size,
                time,
                i64::from(in_worktree),
                asked,
                walks
            ]));
        }
        let links = self.links(&db)?;
        let mut strongest: HashMap<(usize, usize), i64> = HashMap::new();
        for (a, b, n) in links.iter() {
            if let (Some(a), Some(b)) = (at.get(a), at.get(b))
                && a != b
            {
                *strongest.entry((*a.min(b), *a.max(b))).or_default() += n;
            }
        }
        let mut sorted: Vec<_> = strongest.into_iter().collect();
        sorted.sort_unstable_by_key(|(k, n)| (std::cmp::Reverse(*n), *k));
        let mut count = vec![0; files.len()];
        let mut kept = vec![];
        for ((a, b), n) in sorted {
            // One end may be a file everybody uses; the other still wants its links.
            if count[a] < LINKS || count[b] < LINKS {
                count[a] += 1;
                count[b] += 1;
                kept.push([a as i64, b as i64, n]);
            }
        }
        Ok(json!({"groups": groups, "files": files, "links": kept}))
    }

    fn file(&self, config: &Config, path: &str) -> Result<Value> {
        let db = index::open(&config.database)?;
        let (full, main_path, size, time): (String, String, i64, i64) = db
            .query_row(
                "SELECT full,main_path,size,mtime/1000000000 FROM file WHERE path=?1",
                [path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .with_context(|| format!("{path} is not in the index any more"))?;
        let parts = db
            .prepare(&format!(
                "SELECT {} WHERE f.path=?1 AND s.kind NOT IN ('file','{}') ORDER BY s.first,s.last DESC LIMIT 600",
                show::PLACE,
                parse::COMMIT
            ))?
            .query_map([path], show::place)?
            .map(|p| {
                p.map(|p| {
                    json!({"name": p.name, "kind": p.kind, "line": p.line, "first": p.first, "last": p.last,
                           "summary": p.summary.lines().next().unwrap_or("")})
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (mut uses, mut used_by) = (vec![], vec![]);
        for (defines, reads, n) in self.links(&db)?.iter() {
            if reads == path {
                uses.push((*n, defines.clone()));
            } else if defines == path {
                used_by.push((*n, reads.clone()));
            }
        }
        for l in [&mut uses, &mut used_by] {
            l.sort_unstable_by(|a, b| b.cmp(a));
            l.truncate(60);
        }
        let notes: Vec<Value> = journal::open_list(&journal::open(config)?, &db)?
            .into_iter()
            .filter(|n| {
                n["paths"].as_array().is_some_and(|l| {
                    l.iter().filter_map(Value::as_str).any(|p| {
                        main_path
                            .strip_prefix(p)
                            .is_some_and(|r| r.is_empty() || r.starts_with('/'))
                    })
                })
            })
            .collect();
        let exact = exact::Current::load(&db)?.covers(path);
        Ok(
            json!({"path": path, "full": full, "size": size, "time": time, "parts": parts, "uses": uses,
                  "used_by": used_by, "notes": notes, "exact": exact}),
        )
    }
}

/// Which files use names of which: exact where analyzed, otherwise by names only one file defines.
fn read_links(db: &Connection) -> Result<Links> {
    let pairs = |sql: &str| -> Result<Links> {
        Ok(db
            .prepare(sql)?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?)
    };
    let mut out = pairs(
        "SELECT s.path,u.path,count(*) FROM analysis a JOIN exact_symbol s ON s.id BETWEEN a.first AND a.last
         JOIN exact_use u ON u.symbol=s.id WHERE s.path IS NOT NULL AND s.path<>u.path GROUP BY 1,2",
    )?;
    let analyzed: std::collections::HashSet<String> = db
        .prepare("SELECT DISTINCT path FROM exact_file")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let by_name = pairs(
        "SELECT a.path,b.path,count(*) FROM (SELECT name,min(file) AS file FROM symbol WHERE kind<>'file' AND length(name)>=6
           GROUP BY name HAVING count(DISTINCT file)=1) y
         JOIN name n ON n.name=y.name JOIN mention m ON m.name=n.id
         JOIN file a ON a.id=y.file JOIN file b ON b.id=m.file WHERE m.file<>y.file GROUP BY 1,2",
    )?;
    out.extend(
        by_name
            .into_iter()
            .filter(|(a, b, _)| !(analyzed.contains(a) && analyzed.contains(b))),
    );
    Ok(out)
}

fn live(config: &Config, after: i64, shift: i64) -> Result<Value> {
    let usage = usage::open(config)?;
    let db = index::open(&config.database)?;
    let shift = shift.clamp(-50_400, 50_400);
    let midnight = (now() + shift).div_euclid(86_400) * 86_400 - shift;
    let newest: i64 = usage.query_row("SELECT coalesce(max(id),0) FROM event", [], |r| r.get(0))?;
    let one = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0));
    Ok(json!({
        "newest": newest,
        "events": usage::events(&usage, after, 40)?,
        "today": usage::totals(&usage, midnight)?,
        "all": usage::totals(&usage, 0)?,
        "days": usage::saved_by_day(&usage, 14, shift)?,
        "analyzing": background::lock(config, Wait::No)?.is_none(),
        "files": one("SELECT count(*) FROM file")?,
        "last_change": one("SELECT coalesce(max(mtime),0)/1000000000 FROM file")?,
        "now": now(),
    }))
}

fn find(config: &Config, q: &str) -> Result<Value> {
    if q.trim().is_empty() {
        return Ok(json!({"hits": [], "us": 0}));
    }
    let mut db = index::open(&config.database)?;
    index::refresh(config, &mut db)?;
    let started = Instant::now();
    let learned = myelin::recall(&journal::open(config)?, &db, q)?;
    let mut hits = vec![];
    for (docs, max) in [(false, 12), (true, 5)] {
        for h in search::ask(config, &db, q, docs, max, &learned)?.hits {
            hits.push(
                json!({"path": h.path, "line": h.line, "name": h.name, "kind": h.kind, "summary": h.summary,
                              "doc": docs, "walks": h.walks, "time": h.mtime / 1_000_000_000}),
            );
        }
    }
    Ok(json!({"hits": hits, "us": started.elapsed().as_micros() as u64}))
}

fn code(config: &Config, path: &str, line: i64) -> Result<Value> {
    let db = index::open(&config.database)?;
    let full: String = db
        .query_row("SELECT full FROM file WHERE path=?1", [path], |r| r.get(0))
        .with_context(|| format!("{path} is not in the index any more"))?;
    let line = line.max(1) as usize;
    let place = show::around(&db, path, line)?;
    let (first, last) = place
        .as_ref()
        .map_or((line, line + 60), |p| (p.first, p.last));
    let text = String::from_utf8_lossy(&std::fs::read(full)?).into_owned();
    let lines: Vec<&str> = text
        .lines()
        .skip(first - 1)
        .take((last + 1 - first).min(600))
        .collect();
    Ok(
        json!({"path": path, "first": first, "last": last, "lines": lines,
              "name": place.map_or(String::new(), |p| p.name)}),
    )
}

fn agents(config: &Config) -> Result<Value> {
    let db = index::open(&config.database)?;
    let asked = usage::by_agent(&usage::open(config)?, now() - 86_400)?;
    let asked: Vec<Value> = asked
        .into_iter()
        .map(|(name, questions, last)| json!({"name": name, "questions": questions, "last": last}))
        .collect();
    Ok(json!({"asked": asked, "notes": journal::open_list(&journal::open(config)?, &db)?}))
}

// ---------- settings ----------

fn settings(config: &Config, config_path: &Path) -> Result<Value> {
    let db = index::open(&config.database)?;
    let count = |name: &str| -> Result<i64> {
        Ok(db.query_row(
            "SELECT count(*) FROM file WHERE main_path=?1 OR main_path>=?1||'/' AND main_path<?1||'0'",
            [name],
            |r| r.get(0),
        )?)
    };
    let of_repo = |name: &str| {
        config
            .repo
            .iter()
            .any(|r| r.dirs.iter().any(|d| format!("{}/{d}", r.name) == name))
    };
    let mut roots = vec![];
    for r in &config.root {
        roots.push(
            json!({"name": r.name, "path": r.path, "ext": r.ext, "exists": r.path.exists(),
                          "files": count(&r.name)?, "repo": of_repo(&r.name)}),
        );
    }
    let mut projects = vec![];
    for a in &config.analyze {
        let last: Option<i64> = db
            .query_row("SELECT time FROM analysis WHERE name=?1", [&a.name], |r| {
                r.get(0)
            })
            .ok();
        projects.push(json!({"name": a.name, "auto_minutes": a.auto_minutes, "last": last}));
    }
    let size = |p: &Path| p.metadata().map_or(0, |m| m.len());
    let (runs, seconds) = background::load(&db)?;
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "config": config_path,
        "project": config_path.file_stem().map(|s| s.to_string_lossy()),
        "server": config.server,
        "native": NATIVE,
        "auto_update": config.auto_update,
        "roots": roots,
        "projects": projects,
        "connect": connect::state(config_path)?,
        "skip_dirs": config.skip_dirs,
        "index_bytes": size(&config.database),
        "analysis_runs": runs,
        "analysis_seconds": seconds,
        "exact_files": exact::Current::load(&db)?.len(),
    }))
}

/// Changes one setting and leaves everything else in the file as it is, comments included.
fn change(path: &Path, wanted: &Value) -> Result<()> {
    use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};
    let old = std::fs::read_to_string(path)?;
    let mut doc: DocumentMut = old.parse()?;
    let named = |t: &Table, name: &str| t.get("name").and_then(Item::as_str) == Some(name);
    let text = |key: &str| wanted[key].as_str().unwrap_or("").trim().to_string();
    match text("set").as_str() {
        key @ ("server" | "auto_update") => {
            doc[key] = value(wanted["value"].as_bool().context("on or off?")?);
        }
        "skip_dirs" => {
            let mut list = Array::new();
            for d in wanted["value"].as_array().context("not a list")? {
                let d = d.as_str().unwrap_or("").trim();
                if d.is_empty() || d.contains(['/', '\\']) {
                    bail!("`{d}` is not the name of a directory");
                }
                list.push(d);
            }
            doc["skip_dirs"] = value(list);
        }
        "auto_minutes" => {
            let name = text("name");
            let project = doc
                .get_mut("analyze")
                .and_then(Item::as_array_of_tables_mut)
                .and_then(|l| l.iter_mut().find(|t| named(t, &name)))
                .with_context(|| format!("no project called {name}"))?;
            match wanted["value"].as_i64() {
                Some(n @ 5..=10_080) => project["auto_minutes"] = value(n),
                Some(_) => bail!("between 5 minutes and a week"),
                None => drop(project.remove("auto_minutes")),
            }
        }
        "add_root" => {
            let (dir, name) = (text("path").replace('\\', "/"), text("name"));
            if !Path::new(&dir).is_absolute() || !Path::new(&dir).exists() {
                bail!("{dir} does not exist; give the full path");
            }
            if name.is_empty() {
                bail!("give it a name");
            }
            let list = doc
                .entry("root")
                .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
                .as_array_of_tables_mut()
                .context("`root` is not a list of tables")?;
            if list.iter().any(|t| named(t, &name)) {
                bail!("{name} is there already");
            }
            let mut table = Table::new();
            table["path"] = value(dir);
            table["name"] = value(name);
            if wanted["docs"].as_bool() == Some(true) {
                table["ext"] = value(Array::from_iter(["md"]));
            }
            list.push(table);
        }
        "remove_root" => {
            let (name, dir) = (text("name"), text("path"));
            let list = doc
                .get_mut("root")
                .and_then(Item::as_array_of_tables_mut)
                .context("nothing to remove")?;
            let docs = wanted["docs"].as_bool() == Some(true);
            let at = list
                .iter()
                .position(|t| {
                    let only_docs = t
                        .get("ext")
                        .and_then(Item::as_array)
                        .is_some_and(|e| e.iter().all(|x| x.as_str() == Some("md")));
                    named(t, &name)
                        && t.get("path").and_then(Item::as_str) == Some(&dir)
                        && only_docs == docs
                })
                .with_context(|| format!("no directory called {name}"))?;
            list.remove(at);
        }
        other => bail!("unknown setting `{other}`"),
    }
    // Only a file that can be read back takes the place of the old one, which is kept next to it.
    let new = path.with_extension("toml.new");
    std::fs::write(&new, doc.to_string())?;
    if let Err(e) = Config::load(&new) {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    std::fs::write(path.with_extension("toml.before"), old)?;
    std::fs::rename(&new, path)?;
    Ok(())
}

/// Runs until the window has been closed for a while.
pub fn serve(config: Config, config_path: &Path) -> Result<()> {
    let Some(_lock) = lock(&config) else {
        return Ok(());
    };
    // The browser keeps what was chosen in the window per address, so the same project gets the same port if it is free.
    let usual = crate::text::plain_hash(&std::path::absolute(config_path)?.to_string_lossy())
        % 10_000
        + 20_000;
    let listener = TcpListener::bind(("127.0.0.1", usual as u16))
        .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))?;
    let port = listener.local_addr()?.port();
    // The standard library seeds this from the operating system's random source.
    let random = |n: u64| {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(n);
        h.finish()
    };
    let key = format!("{:016x}{:016x}", random(1), random(2));
    let address = address_path(&config);
    update::now_and_then(&config);
    let window = Arc::new(Window {
        config: Mutex::new(Arc::new(config)),
        config_path: std::path::absolute(config_path)?,
        key: key.clone(),
        port,
        last: Mutex::new(Instant::now()),
        links: Mutex::default(),
    });
    std::fs::write(&address, format!("http://127.0.0.1:{port}/#{key}"))?;
    let accepting = window.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let window = accepting.clone();
            std::thread::spawn(move || {
                let _ = window.handle(&stream);
            });
        }
    });
    let born = std::env::current_exe()
        .and_then(|p| p.metadata())
        .and_then(|m| m.modified())
        .ok();
    while held(&window.last).elapsed() < IDLE {
        std::thread::sleep(Duration::from_secs(1));
        let exe = std::env::current_exe()
            .and_then(|p| p.metadata())
            .and_then(|m| m.modified())
            .ok();
        if exe != born {
            break; // a new version was installed
        }
    }
    let _ = std::fs::remove_file(address);
    Ok(())
}
