//! The persistent index: a single SQLite file. Every command first re-reads only what changed on disk,
//! so there is no daemon to run and no rebuild to remember. Any number of processes may use it at once.
use crate::branches;
use crate::config::{Config, Root, code_extensions};
use crate::{background, exact, history, parse, text};
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Each part is rebuilt on its own when its version changes: a new parser does not throw away an analysis
/// that took minutes. Bump a version when that part's tables, or what is written to them, change.
const PARTS: [(&str, i64, &str); 4] = [
    ("index", 10, SCHEMA),
    ("exact", 1, exact::SCHEMA),
    ("history", 2, history::SCHEMA),
    ("background", 2, background::SCHEMA),
];
/// Version of the layout as a whole (which parts there are and how their versions are stored).
const LAYOUT: i64 = 9;
/// Section ids of documents start here, so code and documents are two ranges of one table.
pub const DOC_ID: i64 = 1 << 40;
const MAX_FILE_BYTES: u64 = 1_500_000;

const SCHEMA: &str = "
CREATE TABLE file(id INTEGER PRIMARY KEY, path TEXT UNIQUE NOT NULL, full TEXT NOT NULL, main_path TEXT NOT NULL, in_worktree INTEGER NOT NULL,
  mtime INTEGER NOT NULL, size INTEGER NOT NULL, factor REAL NOT NULL);
CREATE TABLE section(id INTEGER PRIMARY KEY, file INTEGER NOT NULL, line INTEGER NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
  summary TEXT NOT NULL, weight REAL NOT NULL, words BLOB NOT NULL, first INTEGER NOT NULL, last INTEGER NOT NULL, implements TEXT NOT NULL);
CREATE INDEX section_file ON section(file);
CREATE TABLE word(id INTEGER PRIMARY KEY, word TEXT UNIQUE NOT NULL);
CREATE TABLE posting(word INTEGER NOT NULL, section INTEGER NOT NULL, tf INTEGER NOT NULL, PRIMARY KEY(word, section)) WITHOUT ROWID;
CREATE TABLE symbol(file INTEGER NOT NULL, name TEXT NOT NULL, folded TEXT NOT NULL, kind TEXT NOT NULL, line INTEGER NOT NULL);
CREATE INDEX symbol_folded ON symbol(folded);
CREATE INDEX symbol_file ON symbol(file);
CREATE TABLE name(id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL);
CREATE TABLE mention(name INTEGER NOT NULL, file INTEGER NOT NULL, lines TEXT NOT NULL, PRIMARY KEY(name, file)) WITHOUT ROWID;
CREATE INDEX mention_file ON mention(file);
CREATE TABLE total(docs INTEGER PRIMARY KEY, sections INTEGER NOT NULL);
CREATE TABLE worktree_cache(tree TEXT PRIMARY KEY, known TEXT NOT NULL);
";

/// A file found on disk.
struct Found {
    path: String,
    full: PathBuf,
    /// The path this file has (or would have) in the main tree.
    main_path: String,
    in_worktree: bool,
    mtime: i64,
    size: i64,
    factor: f64,
}

#[derive(Default, Debug)]
pub struct Report {
    pub updated: usize,
    pub removed: usize,
    pub warnings: Vec<String>,
    /// Another process was writing, so changes seen on disk are not in the index yet.
    pub incomplete: bool,
    pub ms: u128,
}

/// Opens a database file that other processes may be creating at this very moment.
pub fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(20))?;
    // SQLite does not wait on its own when two processes switch a new file to WAL.
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match db.execute_batch("PRAGMA journal_mode=WAL") {
            Err(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            done => {
                done?;
                return Ok(db);
            }
        }
    }
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut db = connect(path)?;
    db.execute_batch(
        "PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536; PRAGMA mmap_size=268435456;",
    )?;
    if !is_current(&db)? {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        update_schema(&tx)?;
        tx.commit()?;
    }
    Ok(db)
}

fn layout(db: &Connection) -> Result<i64> {
    Ok(db.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

fn versions(db: &Connection) -> Result<HashMap<String, i64>> {
    Ok(db
        .prepare("SELECT name,version FROM part")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?)
}

fn is_current(db: &Connection) -> Result<bool> {
    if layout(db)? != LAYOUT {
        return Ok(false);
    }
    let have = versions(db)?;
    Ok(PARTS.iter().all(|(name, v, _)| have.get(*name) == Some(v)))
}

/// Drops and recreates the parts that are out of date. A database written by a newer program is left alone.
fn update_schema(tx: &Connection) -> Result<()> {
    let newer = || {
        anyhow::anyhow!(
            "this index was written by a newer version of dubsar; use that one (nothing was changed)"
        )
    };
    let mut have = match layout(tx)? {
        LAYOUT => versions(tx)?,
        // The last layout without separate versions; its other parts are the same as version 1.
        8 => ["exact", "history", "background"]
            .map(|p| (p.to_string(), 1))
            .into(),
        old if old > LAYOUT => return Err(newer()),
        _ => HashMap::new(),
    };
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS part(name TEXT PRIMARY KEY, version INTEGER NOT NULL)",
    )?;
    for (name, version, schema) in PARTS {
        match have.remove(name) {
            Some(v) if v == version => {}
            Some(v) if v > version => return Err(newer()),
            _ => {
                for table in schema
                    .split("CREATE TABLE ")
                    .skip(1)
                    .filter_map(|t| t.split('(').next())
                {
                    tx.execute_batch(&format!("DROP TABLE IF EXISTS \"{table}\""))?;
                }
                tx.execute_batch(schema)?;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO part VALUES(?1,?2)",
            params![name, version],
        )?;
    }
    tx.pragma_update(None, "user_version", LAYOUT)?;
    Ok(())
}

fn nanos(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

fn extension(name: &str) -> String {
    name.rsplit_once('.')
        .map_or(String::new(), |x| x.1.to_lowercase())
}

fn found(
    path: String,
    full: PathBuf,
    main_path: Option<String>,
    meta: &std::fs::Metadata,
) -> Found {
    Found {
        in_worktree: main_path.is_some(),
        main_path: main_path.unwrap_or_else(|| path.clone()),
        path,
        full,
        mtime: meta.modified().map_or(0, nanos),
        size: meta.len() as i64,
        factor: 1.0,
    }
}

fn walk(config: &Config, root: &Root, dir: &Path, relative: &str, depth: usize) -> Vec<Found> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let (mut files, mut dirs) = (vec![], vec![]);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(meta) = entry.metadata() else { continue };
        let path = if relative.is_empty() {
            name.clone()
        } else {
            format!("{relative}/{name}")
        };
        if meta.is_dir() {
            if depth > 1 && !config.skips_dir(&name) {
                dirs.push((entry.path(), path));
            }
        } else if meta.is_file()
            && meta.len() <= MAX_FILE_BYTES
            && root.ext.contains(&extension(&name))
            && !config.skips_file(&name)
        {
            let path = if root.name.is_empty() {
                path
            } else {
                format!("{}/{path}", root.name)
            };
            files.push(found(path, entry.path(), None, &meta));
        }
    }
    files.extend(
        dirs.par_iter()
            .map(|(dir, path)| walk(config, root, dir, path, depth - 1))
            .flatten()
            .collect::<Vec<_>>(),
    );
    files
}

fn scan_root(config: &Config, root: &Root) -> Vec<Found> {
    if root.path.is_file() {
        return root
            .path
            .metadata()
            .map(|m| found(root.name.clone(), root.path.clone(), None, &m))
            .into_iter()
            .collect();
    }
    let mut files = walk(config, root, &root.path, "", root.depth);
    if let Some(index) = &root.index {
        let links = std::fs::read_to_string(root.path.join(index)).unwrap_or_default();
        for f in &mut files {
            let name = f.path.rsplit('/').next().unwrap_or("");
            if !links.contains(&format!("({name})")) {
                f.factor = 0.4;
            }
        }
    }
    files
}

/// What is on disk now.
fn scan(config: &Config, db: &Connection, warnings: &mut Vec<String>) -> Result<Scan> {
    let mut missing = vec![];
    for root in config.root.iter().filter(|r| !r.path.exists()) {
        warnings.push(format!(
            "root not found: {} (keeping what was indexed; fix the config)",
            root.path.display()
        ));
        missing.push(root.name.clone());
    }
    let scanned: Vec<Vec<Found>> = config
        .root
        .par_iter()
        .map(|r| scan_root(config, r))
        .collect();
    let mut all: HashMap<String, Found> = scanned
        .into_iter()
        .flatten()
        .map(|f| (f.path.clone(), f))
        .collect();
    let mut news = vec![];
    for repo in &config.repo {
        let (main, trees) = branches::active(repo);
        if main.is_empty() {
            warnings.push(format!("not a git tree: {}", repo.path.display()));
            continue;
        }
        news.extend(history::news(db, repo, &main, &trees)?);
        let mut stored = vec![];
        for tree in &trees {
            let q = "SELECT known FROM worktree_cache WHERE tree=?1";
            let text: Option<String> = db
                .query_row(q, [tree.path.to_string_lossy()], |r| r.get(0))
                .optional()?;
            stored.push(
                text.and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_default(),
            );
        }
        let looked: Vec<(HashMap<String, Found>, Option<branches::Known>)> = trees
            .par_iter()
            .zip(&stored)
            .map(|(tree, known)| {
                let shown = branches::shown_name(repo, tree);
                let dir = |d: &String| Root {
                    path: tree.path.join(d),
                    name: d.clone(),
                    ext: code_extensions(),
                    depth: usize::MAX,
                    index: None,
                };
                let files: Vec<Found> = repo
                    .dirs
                    .par_iter()
                    .map(|d| scan_root(config, &dir(d)))
                    .flatten()
                    .collect();
                let on_disk: Vec<_> = files
                    .iter()
                    .map(|f| (f.path.clone(), f.mtime, f.size))
                    .collect();
                let known = branches::update(repo, &main, tree, &on_disk, known);
                let renamed = files.into_iter().map(|mut f| {
                    let relative = std::mem::take(&mut f.path);
                    f.path = format!("{shown}/{relative}");
                    f.main_path = format!("{}/{relative}", repo.name);
                    f.in_worktree = true;
                    (relative, f)
                });
                (renamed.collect(), known)
            })
            .collect();
        let mut by_tree = HashMap::new();
        let mut current = vec![];
        for ((tree, old), (files, known)) in trees.iter().zip(stored).zip(looked) {
            by_tree.insert(tree.path.as_path(), files);
            match known {
                Some(new) => {
                    if new != old {
                        // Losing this write to another process only means computing it again next time.
                        let _ = db.execute(
                            "INSERT OR REPLACE INTO worktree_cache VALUES(?1,?2)",
                            params![tree.path.to_string_lossy(), serde_json::to_string(&new)?],
                        );
                    }
                    current.push((tree.path.as_path(), new));
                }
                None => {
                    warnings.push(format!(
                        "git failed in worktree {} (keeping what was indexed)",
                        tree.path.display()
                    ));
                    missing.push(branches::shown_name(repo, tree));
                }
            }
        }
        for (tree, files) in branches::winners(current.iter().map(|(t, k)| (*t, k))) {
            let on_disk = by_tree.get_mut(tree);
            let found = on_disk
                .into_iter()
                .flat_map(|d| files.iter().filter_map(|f| d.remove(*f)));
            all.extend(found.map(|f| (f.path.clone(), f)));
        }
    }
    Ok(Scan {
        files: all.into_values().collect(),
        missing,
        news,
    })
}

struct Scan {
    files: Vec<Found>,
    /// Names of missing roots: what is known about them is kept.
    missing: Vec<String>,
    news: Vec<history::News>,
}

struct Known {
    id: i64,
    mtime: i64,
    size: i64,
    factor: f64,
}

fn known_files(db: &Connection) -> Result<HashMap<String, Known>> {
    let mut q = db.prepare("SELECT path,id,mtime,size,factor FROM file")?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get(0)?,
            Known {
                id: r.get(1)?,
                mtime: r.get(2)?,
                size: r.get(3)?,
                factor: r.get(4)?,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

struct Plan<'a> {
    remove: Vec<i64>,
    parse: Vec<&'a Found>,
    refactor: Vec<(i64, f64)>,
}

fn plan<'a>(on_disk: &'a [Found], missing: &[String], known: &HashMap<String, Known>) -> Plan<'a> {
    let paths: HashSet<&str> = on_disk.iter().map(|f| f.path.as_str()).collect();
    let in_missing = |path: &str| {
        missing.iter().any(|m| {
            path == m
                || path
                    .strip_prefix(m.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        })
    };
    let unchanged = |f: &Found| {
        known
            .get(&f.path)
            .is_some_and(|k| k.mtime == f.mtime && k.size == f.size)
    };
    Plan {
        remove: known
            .iter()
            .filter(|(p, _)| !paths.contains(p.as_str()) && !in_missing(p))
            .map(|(_, k)| k.id)
            .collect(),
        parse: on_disk.iter().filter(|f| !unchanged(f)).collect(),
        refactor: on_disk
            .iter()
            .filter(|f| unchanged(f))
            .filter_map(|f| {
                known
                    .get(&f.path)
                    .filter(|k| k.factor != f.factor)
                    .map(|k| (k.id, f.factor))
            })
            .collect(),
    }
}

/// Brings the index up to date with the disk.
pub fn refresh(config: &Config, db: &mut Connection) -> Result<Report> {
    let started = Instant::now();
    let mut report = Report::default();
    let Scan {
        files: on_disk,
        missing,
        news,
    } = scan(config, db, &mut report.warnings)?;
    let first = plan(&on_disk, &missing, &known_files(db)?);
    if news.is_empty()
        && first.remove.is_empty()
        && first.parse.is_empty()
        && first.refactor.is_empty()
    {
        report.ms = started.elapsed().as_millis();
        return Ok(report);
    }
    let tx = match db.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
            report.warnings.push(format!("another process is updating the index; {} changed files may be missing from this answer", first.parse.len()));
            report.incomplete = true;
            return Ok(report);
        }
        Err(e) => return Err(e.into()),
    };
    // Another process may have done the same work while we waited for the lock: look again under it.
    for n in &news {
        history::store(&tx, n)?;
    }
    let known = known_files(&tx)?;
    let todo = plan(&on_disk, &missing, &known);
    for id in &todo.remove {
        remove_file(&tx, *id)?;
    }
    for (id, factor) in &todo.refactor {
        tx.execute("UPDATE file SET factor=?2 WHERE id=?1", params![id, factor])?;
    }
    let mut writer = Writer::new(&tx)?;
    for chunk in todo.parse.chunks(256) {
        let parsed: Vec<_> = chunk
            .par_iter()
            .filter_map(|f| {
                let bytes = std::fs::read(&f.full).ok()?;
                let content = String::from_utf8_lossy(&bytes);
                Some((
                    *f,
                    parse::parse(
                        &f.path,
                        &extension(&f.path),
                        content.trim_start_matches('\u{feff}'),
                    ),
                ))
            })
            .collect();
        for (f, mut p) in parsed {
            let commits = history::messages(&tx, &f.main_path)?;
            p.sections
                .extend(commits.iter().map(|m| parse::commit(&m.text, m.files)));
            if let Some(k) = known.get(&f.path) {
                remove_file(&tx, k.id)?;
            }
            writer.write(f, p)?;
            report.updated += 1;
        }
    }
    report.removed = todo.remove.len();
    // Counting sections reads the whole table, so it is done here and not for every question.
    tx.execute(
        "INSERT OR REPLACE INTO total SELECT id>=?1,count(*) FROM section GROUP BY 1",
        [DOC_ID],
    )?;
    tx.commit()?;
    report.ms = started.elapsed().as_millis();
    Ok(report)
}

fn remove_file(tx: &Connection, id: i64) -> Result<()> {
    let sections: Vec<(i64, Vec<u8>)> = tx
        .prepare_cached("SELECT id,words FROM section WHERE file=?1")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut delete = tx.prepare_cached("DELETE FROM posting WHERE word=?1 AND section=?2")?;
    for (section, words) in sections {
        for w in words.as_chunks::<4>().0 {
            delete.execute([i64::from(u32::from_le_bytes(*w)), section])?;
        }
    }
    for q in [
        "DELETE FROM section WHERE file=?1",
        "DELETE FROM symbol WHERE file=?1",
        "DELETE FROM mention WHERE file=?1",
        "DELETE FROM file WHERE id=?1",
    ] {
        tx.prepare_cached(q)?.execute([id])?;
    }
    Ok(())
}

struct Writer<'a> {
    tx: &'a Connection,
    words: HashMap<String, i64>,
    names: HashMap<String, i64>,
    last_code: i64,
    last_doc: i64,
}

fn intern(
    tx: &Connection,
    cache: &mut HashMap<String, i64>,
    find: &str,
    insert: &str,
    key: &str,
) -> Result<i64> {
    if let Some(id) = cache.get(key) {
        return Ok(*id);
    }
    let id = match tx
        .prepare_cached(find)?
        .query_row([key], |r| r.get(0))
        .optional()?
    {
        Some(id) => id,
        None => tx.prepare_cached(insert)?.insert([key])?,
    };
    cache.insert(key.to_string(), id);
    Ok(id)
}

impl<'a> Writer<'a> {
    fn new(tx: &'a Connection) -> Result<Self> {
        let max = |q: &str| tx.query_row(q, [DOC_ID], |r| r.get::<_, Option<i64>>(0));
        let last_code = max("SELECT max(id) FROM section WHERE id<?1")?.unwrap_or(0);
        let last_doc = max("SELECT max(id) FROM section WHERE id>=?1")?.unwrap_or(DOC_ID);
        Ok(Self {
            tx,
            words: HashMap::new(),
            names: HashMap::new(),
            last_code,
            last_doc,
        })
    }

    fn write(&mut self, f: &Found, parsed: parse::Parsed) -> Result<()> {
        let tx = self.tx;
        let file = tx
            .prepare_cached("INSERT INTO file(path,full,main_path,in_worktree,mtime,size,factor) VALUES(?1,?2,?3,?4,?5,?6,?7)")?
            .insert(params![f.path, f.full.to_string_lossy(), f.main_path, f.in_worktree, f.mtime, f.size, f.factor])?;
        for s in parsed.sections {
            let is_doc = s.kind == "doc";
            let last = if is_doc {
                &mut self.last_doc
            } else {
                &mut self.last_code
            };
            *last += 1;
            let id = *last;
            // BM25 length normalization against a fixed average, so adding files never rewrites old rows.
            let length: f64 = s.terms.values().sum();
            let norm = 0.4 + 0.6 * length / if is_doc { 120.0 } else { 150.0 };
            let mut words = Vec::with_capacity(s.terms.len() * 4);
            for (word, tf) in &s.terms {
                let w = intern(
                    tx,
                    &mut self.words,
                    "SELECT id FROM word WHERE word=?1",
                    "INSERT INTO word(word) VALUES(?1)",
                    word,
                )?;
                words.extend_from_slice(&(w as u32).to_le_bytes());
                tx.prepare_cached("INSERT INTO posting VALUES(?1,?2,?3)")?
                    .execute(params![w, id, ((tf / norm * 100.0) as i64).max(1)])?;
            }
            tx.prepare_cached("INSERT INTO section VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)")?
                .execute(params![
                    id,
                    file,
                    s.line,
                    s.name,
                    s.kind,
                    s.summary,
                    s.weight,
                    words,
                    s.first,
                    s.last,
                    s.implements
                ])?;
        }
        for (name, kind, line) in parsed.symbols {
            tx.prepare_cached("INSERT INTO symbol VALUES(?1,?2,?3,?4,?5)")?
                .execute(params![file, name, text::fold(&name), kind, line])?;
        }
        for (name, lines) in parsed.mentions {
            let id = intern(
                tx,
                &mut self.names,
                "SELECT id FROM name WHERE name=?1",
                "INSERT INTO name(name) VALUES(?1)",
                &name,
            )?;
            let lines = lines
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            tx.prepare_cached("INSERT INTO mention VALUES(?1,?2,?3)")?
                .execute(params![id, file, lines])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_create_the_database_at_once() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..30 {
            let path = dir.path().join(format!("{round}.db"));
            std::thread::scope(|s| {
                for _ in 0..12 {
                    s.spawn(|| open(&path).unwrap());
                }
            });
        }
    }
}
