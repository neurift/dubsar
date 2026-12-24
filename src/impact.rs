//! What else has to be looked at before changing something: who uses it and inside which function, what is
//! reached through a trait, which files usually change with it, and which documents mention it.
use crate::config::Config;
use crate::show::{self, Place};
use crate::{exact, search, text};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

/// Files changed together less often than this share of the commits are coincidence.
const TOGETHER_SHARE: f64 = 0.25;

/// Line numbers shown per function; the function is what has to be read anyway.
const MAX_LINES: usize = 6;

/// Uses grouped by the function they are in: (path, function, is a test, lines)
struct Callers {
    list: Vec<(String, String, bool, Vec<usize>)>,
}

impl Callers {
    fn new<'a>(
        db: &Connection,
        uses: impl Iterator<Item = (&'a str, &'a str)>,
        own: &[(String, usize)],
    ) -> Result<Callers> {
        let mut found: BTreeMap<(String, usize), (String, bool, Vec<usize>)> = BTreeMap::new();
        for (path, lines) in uses {
            for line in lines.split(',').filter_map(|l| l.parse::<usize>().ok()) {
                if own.iter().any(|(p, l)| p == path && *l == line) {
                    continue;
                }
                let place = show::around(db, path, line)?;
                let (at, name, test) = place.map_or((0, String::new(), false), |p| {
                    (p.line, format!(" in {}", p.name), p.test)
                });
                found
                    .entry((path.to_string(), at))
                    .or_insert((name, test, vec![]))
                    .2
                    .push(line);
            }
        }
        let mut list: Vec<_> = found
            .into_iter()
            .map(|((path, _), (name, test, lines))| (path, name, test, lines))
            .collect();
        list.sort_by_key(|x| x.2); // tests last
        Ok(Callers { list })
    }

    fn print(&self, out: &mut String, left: &mut usize) -> Result<()> {
        for (path, name, test, lines) in self.list.iter().take(*left) {
            let more = match lines.len().saturating_sub(MAX_LINES) {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            let lines: Vec<String> = lines.iter().take(MAX_LINES).map(usize::to_string).collect();
            let test = if *test { " (test)" } else { "" };
            writeln!(out, "  {path}:{}{more}{name}{test}", lines.join(","))?;
        }
        if self.list.len() > *left {
            writeln!(out, "  ({} more, use -n)", self.list.len() - *left)?;
        }
        *left = left.saturating_sub(self.list.len());
        Ok(())
    }

    fn summary(&self) -> String {
        let files: HashSet<&str> = self.list.iter().map(|x| x.0.as_str()).collect();
        let tests = self.list.iter().filter(|x| x.2).count();
        let tests = if tests > 0 {
            format!(", {tests} of them tests")
        } else {
            String::new()
        };
        format!("{} places in {} files{tests}", self.list.len(), files.len())
    }
}

/// Methods that implement a trait's method. An analyzer does not count them as uses, but a changed signature breaks them.
fn implementations(db: &Connection, name: &str) -> Result<Vec<Place>> {
    let mut parts = name.rsplit("::");
    let (Some(method), Some(owner)) = (parts.next(), parts.next()) else {
        return Ok(vec![]);
    };
    Ok(show::named(db, method)?
        .into_iter()
        .filter(|p| p.implements == owner)
        .collect())
}

/// Files that were changed in the same commits: (path, commits together, commits of this file)
fn together(db: &Connection, main_path: &str) -> Result<Vec<(String, usize, usize)>> {
    let commits: HashSet<(i64, String)> = db
        .prepare("SELECT time,message FROM history WHERE path=?1")?
        .query_map([main_path], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut count: HashMap<String, usize> = HashMap::new();
    let mut q = db.prepare("SELECT path,message FROM history WHERE time=?1")?;
    for (time, message) in &commits {
        for row in q.query_map([time], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (path, other) = row?;
            if path != main_path && other == *message {
                *count.entry(path).or_default() += 1;
            }
        }
    }
    let mut out: Vec<_> = count
        .into_iter()
        .filter(|(_, n)| *n >= 2 && *n as f64 >= TOGETHER_SHARE * commits.len() as f64)
        .map(|(p, n)| (p, n, commits.len()))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(out)
}

/// Document sections that write this name. Plain words are left out: `limit` is in every plan.
fn documents(config: &Config, db: &Connection, name: &str) -> Result<Vec<Place>> {
    let mut compound = false;
    text::words(name, |_, whole| compound |= whole);
    if !compound {
        return Ok(vec![]);
    }
    let mut out: Vec<Place> = db
        .prepare(&format!(
            "SELECT {} JOIN posting p ON p.section=s.id JOIN word w ON w.id=p.word WHERE w.word=?1 AND s.kind='doc' ORDER BY f.mtime DESC",
            show::PLACE
        ))?
        .query_map([text::fold(name.trim_matches('_'))], show::place)?
        .collect::<Result<_, _>>()?;
    out.sort_by(|a, b| {
        config
            .weight_of(&b.path)
            .total_cmp(&config.weight_of(&a.path))
    });
    Ok(out)
}

fn print_together(
    db: &Connection,
    out: &mut String,
    main_path: &str,
    listed: &HashSet<String>,
) -> Result<()> {
    let files: Vec<_> = together(db, main_path)?
        .into_iter()
        .filter(|(p, ..)| !listed.contains(p))
        .collect();
    if !files.is_empty() {
        writeln!(
            out,
            "USUALLY CHANGED WITH {main_path}, though not listed above:"
        )?;
        for (path, n, of) in files.iter().take(5) {
            writeln!(out, "  {path} ({n} of {of} commits)")?;
        }
    }
    Ok(())
}

/// Everything a file offers to others, most used first.
fn of_file(db: &Connection, out: &mut String, path: &str, max: usize) -> Result<()> {
    let current = exact::Current::load(db)?;
    if !current.covers(path) {
        writeln!(
            out,
            "{path} is not analyzed or changed since; ask for one name: impact Type::name"
        )?;
        return Ok(());
    }
    let mut rows: Vec<(String, i64, usize, usize)> = vec![];
    for e in exact::defined_in(db, path, &current)? {
        let outside: Vec<_> = e.uses.iter().filter(|(p, _)| p != path).collect();
        if !outside.is_empty() {
            let places = outside.iter().map(|(_, l)| l.split(',').count()).sum();
            let line = e.definition.map_or(0, |d| d.1);
            rows.push((e.full_name, line, places, outside.len()));
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse((r.3, r.2)));
    writeln!(
        out,
        "EXACT {path}: {} names are used by other files",
        rows.len()
    )?;
    for (name, line, places, files) in rows.iter().take(max) {
        writeln!(out, "  :{line} {name}, {places} places in {files} files")?;
    }
    if rows.len() > max {
        writeln!(out, "  ({} more, use -n)", rows.len() - max)?;
    }
    Ok(())
}

/// Answers `impact`. Returns the files that would be changed.
pub fn impact(
    config: &Config,
    db: &Connection,
    out: &mut String,
    what: &str,
    max: usize,
) -> Result<Vec<String>> {
    if let [(path, _)] = &show::files(db, what)?[..] {
        of_file(db, out, path, max)?;
        let main_path: Option<String> = db
            .query_row("SELECT main_path FROM file WHERE path=?1", [path], |r| {
                r.get(0)
            })
            .optional()?;
        print_together(db, out, &main_path.unwrap_or_default(), &HashSet::new())?;
        return Ok(vec![path.clone()]);
    }
    let current = exact::Current::load(db)?;
    let found = exact::find(db, what, &current)?;
    let short = what.rsplit("::").next().unwrap_or(what);
    let places = show::named(db, what)?;
    let own: Vec<(String, usize)> = places.iter().map(|p| (p.path.clone(), p.line)).collect();
    let mut left = max;
    let mut listed: HashSet<String> = places.iter().map(|p| p.path.clone()).collect();
    if places.len() > 1 {
        writeln!(
            out,
            "{} things are called {what}; Type::{short} asks for one",
            places.len()
        )?;
    }
    for e in &found {
        let callers = Callers::new(
            db,
            e.uses.iter().map(|(p, l)| (p.as_str(), l.as_str())),
            &[],
        )?;
        let label = if e.outdated { "LIKELY" } else { "EXACT" };
        let place = match &e.definition {
            Some((path, line)) => format!("{path}:{line}"),
            None => "a library".to_string(),
        };
        writeln!(
            out,
            "{label} {} ({}) from {place}: {}",
            e.full_name,
            e.kind,
            callers.summary()
        )?;
        callers.print(out, &mut left)?;
        listed.extend(e.uses.iter().map(|u| u.0.clone()));
        let implemented = implementations(db, &e.full_name)?;
        if !implemented.is_empty() {
            writeln!(out, "IMPLEMENTED in {} places:", implemented.len())?;
            for p in implemented.iter().take(max) {
                writeln!(out, "  {}:{} {}", p.path, p.line, p.name)?;
                listed.insert(p.path.clone());
            }
        }
    }
    let mut traits: Vec<&str> = places.iter().map(|p| p.implements.as_str()).collect();
    traits.sort_unstable();
    traits.dedup();
    for t in traits.into_iter().filter(|t| !t.is_empty()) {
        let through = exact::find(db, &format!("{t}::{short}"), &current)?;
        let uses = || {
            through
                .iter()
                .flat_map(|e| &e.uses)
                .map(|(p, l)| (p.as_str(), l.as_str()))
        };
        let callers = Callers::new(db, uses(), &[])?;
        writeln!(
            out,
            "THROUGH THE TRAIT {t} (may reach this one): {}{}",
            callers.summary(),
            if through.iter().all(|e| e.definition.is_none()) {
                "; library code may call it too"
            } else {
                ""
            }
        )?;
        callers.print(out, &mut left)?;
        listed.extend(uses().map(|u| u.0.to_string()));
    }
    let by_name: Vec<_> = search::uses(config, db, short)?
        .into_iter()
        .filter(|u| !current.covers(&u.path))
        .collect();
    let callers = Callers::new(
        db,
        by_name.iter().map(|u| (u.path.as_str(), u.lines.as_str())),
        &own,
    )?;
    if !callers.list.is_empty() || found.is_empty() {
        writeln!(
            out,
            "BY NAME {short}, in files not analyzed or changed since (may be something else): {}",
            callers.summary()
        )?;
        left = left.max(5);
        callers.print(out, &mut left)?;
        listed.extend(by_name.iter().map(|u| u.path.clone()));
    }
    let mut homes: Vec<&str> = places.iter().map(|p| p.main_path.as_str()).collect();
    homes.sort_unstable();
    homes.dedup();
    for home in homes.into_iter().take(3) {
        print_together(db, out, home, &listed)?;
    }
    let documents = documents(config, db, short)?;
    if !documents.is_empty() {
        writeln!(
            out,
            "WRITTEN ABOUT in {} document sections:",
            documents.len()
        )?;
        for d in documents.iter().take(5) {
            writeln!(out, "  {}:{} § {}", d.path, d.first, d.name)?;
        }
    }
    Ok(own.into_iter().map(|(path, _)| path).collect())
}
