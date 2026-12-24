//! The code itself instead of where it is: one function, type or document section, read from the file as it is now.
use crate::{parse, search, text};
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::fmt::Write;

/// More than this in one answer is more than an agent wants to read by accident.
pub const MAX_LINES: usize = 200;

#[derive(Clone, PartialEq)]
pub struct Place {
    pub path: String,
    pub full: String,
    pub main_path: String,
    pub first: usize,
    /// Where the name is.
    pub line: usize,
    pub last: usize,
    pub name: String,
    pub kind: String,
    pub summary: String,
    pub implements: String,
    pub test: bool,
}

pub const PLACE: &str = "f.path,f.full,f.main_path,s.first,s.line,s.last,s.name,s.kind,s.summary,s.implements,s.weight<1 FROM section s JOIN file f ON f.id=s.file";

pub fn place(r: &Row) -> rusqlite::Result<Place> {
    Ok(Place {
        path: r.get(0)?,
        full: r.get(1)?,
        main_path: r.get(2)?,
        first: r.get::<_, i64>(3)? as usize,
        line: r.get::<_, i64>(4)? as usize,
        last: r.get::<_, i64>(5)? as usize,
        name: r.get(6)?,
        kind: r.get(7)?,
        summary: r.get(8)?,
        implements: r.get(9)?,
        test: r.get(10)?,
    })
}

/// The smallest section around a line. Top-level code outside every definition has none.
pub fn around(db: &Connection, path: &str, line: usize) -> Result<Option<Place>> {
    Ok(db
        .prepare_cached(&format!(
            "SELECT {PLACE} WHERE f.path=?1 AND s.first<=?2 AND s.last>=?2 AND s.kind NOT IN ('file','{}') ORDER BY s.last-s.first LIMIT 1",
            parse::COMMIT
        ))?
        .query_row(params![path, line as i64], place)
        .optional()?)
}

/// Everything with this name. `Type::name` or a longer path narrows it down.
pub fn named(db: &Connection, name: &str) -> Result<Vec<Place>> {
    let hidden = search::superseded(db)?;
    let parts: Vec<&str> = name.split("::").collect();
    let last = parts[parts.len() - 1];
    let mut q = db.prepare_cached(
        "SELECT f.path,y.line,f.main_path,f.in_worktree FROM symbol y JOIN file f ON f.id=y.file
         WHERE y.folded=?1 AND y.name=?2 AND y.kind<>'file' ORDER BY f.path,y.line",
    )?;
    let rows = q.query_map([text::fold(last), last.to_string()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)? as usize,
            r.get::<_, String>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    // How many of the qualifiers a place confirms: by its type, or by its file and directory names.
    let mut found: Vec<(usize, Place)> = vec![];
    for row in rows {
        let (path, line, main_path, in_worktree) = row?;
        if !in_worktree && hidden.contains(&main_path) {
            continue;
        }
        let Some(p) = around(db, &path, line)? else {
            continue;
        };
        let mut scope: Vec<&str> = p.name.split("::").collect();
        if p.line == line {
            scope.pop();
        }
        let stem = path.rsplit_once('.').map_or(path.as_str(), |x| x.0);
        let fits = parts[..parts.len() - 1]
            .iter()
            .filter(|q| scope.contains(q) || stem.split('/').any(|d| d == **q))
            .count();
        if !found.iter().any(|(_, old)| *old == p) {
            found.push((fits, p));
        }
    }
    let best = found.iter().map(|f| f.0).max().unwrap_or(0);
    Ok(found
        .into_iter()
        .filter(|f| f.0 == best)
        .map(|f| f.1)
        .collect())
}

/// Indexed files this path may mean: as shown in answers, as on disk, or only its end.
pub fn files(db: &Connection, path: &str) -> Result<Vec<(String, String)>> {
    let path = path.replace('\\', "/");
    let exact: Option<(String, String)> = db
        .query_row(
            "SELECT path,full FROM file WHERE path=?1 OR replace(full,'\\','/')=?1 COLLATE NOCASE ORDER BY path<>?1",
            [&path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some(f) = exact {
        return Ok(vec![f]);
    }
    let hidden = search::superseded(db)?;
    let mut q = db.prepare(
        "SELECT path,full,main_path,in_worktree FROM file WHERE substr(path,-length(?1)-1)='/'||?1 ORDER BY path",
    )?;
    let rows = q.query_map([&path], |r| {
        Ok((
            (r.get(0)?, r.get(1)?),
            r.get::<_, String>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    let mut out = vec![];
    for row in rows {
        let (file, main_path, in_worktree) = row?;
        if in_worktree || !hidden.contains(&main_path) {
            out.push(file);
        }
    }
    Ok(out)
}

/// `path:12` or `path:12-40`
fn split_lines(what: &str) -> Option<(&str, usize, Option<usize>)> {
    let (path, lines) = what.rsplit_once(':')?;
    let (from, to) = match lines.split_once('-') {
        Some((a, b)) => (a, Some(b.parse().ok()?)),
        None => (lines, None),
    };
    (!path.is_empty()).then_some((path, from.parse().ok()?, to))
}

fn title(p: &Place) -> String {
    let name = if p.name.is_empty() {
        String::new()
    } else {
        format!("  {} ({})", p.name, p.kind)
    };
    format!("{}:{}-{}{name}", p.path, p.first, p.last)
}

/// Prints lines `first..=last` of a file, at most `max` of them. Returns how many were printed.
fn print(
    out: &mut String,
    title: &str,
    path: &str,
    full: &str,
    (first, last): (usize, usize),
    max: usize,
) -> Result<usize> {
    let bytes = std::fs::read(full)?;
    let content = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = content.trim_start_matches('\u{feff}').lines().collect();
    let last = last.min(lines.len());
    let first = first.max(1);
    if first > last {
        bail!("{path} has only {} lines", lines.len());
    }
    let shown = (last - first + 1).min(max.max(1));
    writeln!(out, "{title}")?;
    for line in &lines[first - 1..first - 1 + shown] {
        writeln!(out, "{line}")?;
    }
    let next = first + shown;
    if next <= last {
        writeln!(
            out,
            "({} more lines: show {path}:{next}-{last})",
            last - next + 1
        )?;
    }
    Ok(shown)
}

pub fn print_place(out: &mut String, p: &Place, max: usize) -> Result<usize> {
    print(out, &title(p), &p.path, &p.full, (p.first, p.last), max)
}

fn outline(db: &Connection, out: &mut String, path: &str, max: usize) -> Result<()> {
    let places: Vec<Place> = db
        .prepare(&format!(
            "SELECT {PLACE} WHERE f.path=?1 AND s.kind NOT IN ('file','{}') ORDER BY s.first,s.last DESC",
            parse::COMMIT
        ))?
        .query_map([path], place)?
        .collect::<Result<_, _>>()?;
    let lines: i64 = db.query_row(
        "SELECT coalesce(max(last),0) FROM section s JOIN file f ON f.id=s.file WHERE f.path=?1",
        [path],
        |r| r.get(0),
    )?;
    writeln!(out, "{path}: {lines} lines, {} parts", places.len())?;
    for p in places.iter().take(max) {
        let summary: String = p
            .summary
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(90)
            .collect();
        let summary = if summary.is_empty() {
            summary
        } else {
            format!(" | {summary}")
        };
        writeln!(
            out,
            "  {}-{}  {} ({}){summary}",
            p.first, p.last, p.name, p.kind
        )?;
    }
    if places.len() > max {
        writeln!(out, "(shortened, use -n for more)")?;
    }
    Ok(())
}

/// Answers `show`: a name, a place, or a file. Returns the files it is about.
pub fn show(db: &Connection, out: &mut String, what: &str, max: usize) -> Result<Vec<String>> {
    let what = what.trim();
    let (path, lines) = match split_lines(what) {
        Some((path, from, to)) => (path, Some((from, to))),
        None => (what, None),
    };
    let found = files(db, path)?;
    if found.len() > 1 {
        writeln!(out, "{} files are called {path}:", found.len())?;
        for (path, _) in found.iter().take(20) {
            writeln!(out, "  {path}")?;
        }
        return Ok(vec![]);
    }
    if let (Some((path, full)), Some((from, to))) = (found.first(), lines) {
        if to.is_none()
            && let Some(p) = around(db, path, from)?
        {
            print_place(out, &p, max)?;
        } else {
            // Between definitions there is no section to show, so a few lines around the place.
            let range = to.map_or((from.saturating_sub(10), from + 20), |to| (from, to));
            print(
                out,
                &format!("{path}:{}", range.0.max(1)),
                path,
                full,
                range,
                max,
            )?;
        }
        return Ok(vec![path.clone()]);
    }
    if let Some((path, _)) = found.first() {
        outline(db, out, path, max)?;
        return Ok(vec![path.clone()]);
    }
    if lines.is_some() {
        writeln!(out, "no indexed file {path}")?;
        return Ok(vec![]);
    }
    let places = named(db, what)?;
    let total: usize = places.iter().map(|p| p.last - p.first + 1).sum();
    if places.is_empty() {
        writeln!(out, "nothing is called {what}; try: ask \"{what}\"")?;
    } else if places.len() == 1 || total <= max && places.len() <= 5 {
        for p in &places {
            print_place(out, p, max)?;
        }
    } else {
        writeln!(
            out,
            "{} places define {what}; pick one with Type::{what} or path:line",
            places.len()
        )?;
        for p in places.iter().take(30) {
            writeln!(
                out,
                "  {}  {} ({}), {} lines",
                format_args!("{}:{}", p.path, p.line),
                p.name,
                p.kind,
                p.last - p.first + 1
            )?;
        }
    }
    Ok(places.into_iter().map(|p| p.path).collect())
}
