//! Turns a question into the text of an answer. The command line, the server and MCP all go through here.
use crate::{
    background::{self, Wait},
    branches,
    config::Config,
    exact, grep, impact, index, journal, myelin, proof, search, show, targets,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

/// A question, however it arrived.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Args {
    pub command: String,
    pub subject: String,
    pub limit: Option<usize>,
    pub code: bool,
    pub docs: bool,
    /// `ask`: also print the code of the best answer
    pub show: bool,
    /// `ask`: what words of the question are called in this project, `hair=saç, near=yakın`
    pub means: String,
    /// `run`: also what this agent has already seen
    pub full: bool,
    /// `grep`: only files with this in their path; `run`: the directory
    pub inside: String,
    /// Who is asking.
    pub agent: String,
    /// `doing`, `tried`: the files it is about
    pub files: Vec<String>,
    pub hours: Option<u64>,
    /// `report`: the version it was seen on
    pub commit: String,
    /// Where the question was asked, for relative paths.
    pub dir: String,
}

pub struct Answer {
    pub text: String,
    /// The files it is about, best first.
    pub files: Vec<String>,
}

pub fn shorten(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max {
        s
    } else {
        s.chars().take(max - 1).chain(['…']).collect()
    }
}

/// Nanoseconds since 1970 -> YYYY-MM-DD in UTC (Howard Hinnant's civil_from_days)
pub fn date(nanos: i64) -> String {
    let z = nanos.div_euclid(86_400_000_000_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    format!(
        "{}-{month:02}-{:02}",
        yoe + era * 400 + i64::from(month <= 2),
        doy - (153 * mp + 2) / 5 + 1
    )
}

fn print_uses(
    out: &mut String,
    config: &Config,
    db: &Connection,
    name: &str,
    max: usize,
) -> Result<()> {
    let current = exact::Current::load(db)?;
    let exact = exact::find(db, name, &current)?;
    let short = name.rsplit("::").next().unwrap_or(name);
    let mut left = max;
    for e in &exact {
        let place = match &e.definition {
            Some((path, line)) => format!("defined {path}:{line}"),
            None => "from a library".to_string(),
        };
        let label = if e.outdated {
            "LIKELY (definition changed since analysis)"
        } else {
            "EXACT"
        };
        writeln!(
            out,
            "{label} {} ({}), {place}, used in {} files",
            e.full_name,
            e.kind,
            e.uses.len()
        )?;
        for (path, lines) in e.uses.iter().take(left) {
            writeln!(out, "  {path}:{}", shorten(lines, 60))?;
        }
        left = left.saturating_sub(e.uses.len());
    }
    // Analyzed files are already answered; what remains is known by name only.
    let (known, unknown): (Vec<_>, Vec<_>) = search::uses(config, db, short)?
        .into_iter()
        .partition(|u| current.covers(&u.path));
    if !unknown.is_empty() || exact.is_empty() {
        writeln!(
            out,
            "BY NAME {short}: {} files not analyzed or changed since (may be something else with this name)",
            unknown.len()
        )?;
        for u in unknown.iter().take(left.max(5)) {
            let definition = u.definition.as_ref().map_or(String::new(), |(line, kind)| {
                format!("  DEFINED {kind}:{line}")
            });
            writeln!(out, "  {}:{}{definition}", u.path, shorten(&u.lines, 60))?;
        }
    }
    let answered: std::collections::HashSet<(&str, &str)> = exact
        .iter()
        .flat_map(|e| {
            e.uses
                .iter()
                .flat_map(|(p, lines)| lines.split(',').map(move |l| (p.as_str(), l)))
        })
        .collect();
    let defined: Vec<(&str, String)> = exact
        .iter()
        .filter_map(|e| {
            e.definition
                .as_ref()
                .map(|(p, l)| (p.as_str(), l.to_string()))
        })
        .collect();
    let other: usize = known
        .iter()
        .map(|u| {
            u.lines
                .split(',')
                .filter(|l| {
                    !answered.contains(&(u.path.as_str(), *l))
                        && !defined.iter().any(|(p, d)| *p == u.path && d == l)
                })
                .count()
        })
        .sum();
    if other > 0 {
        writeln!(
            out,
            "({other} more lines in analyzed files contain `{short}` but mean something else: a local, another type, or code disabled in this build)"
        )?;
    }
    let mut traits: Vec<String> = show::named(db, name)?
        .into_iter()
        .map(|p| p.implements)
        .filter(|t| !t.is_empty())
        .collect();
    traits.sort_unstable();
    traits.dedup();
    if !traits.is_empty() && traits.len() <= 3 {
        writeln!(
            out,
            "(implements {}: calls through the trait are not listed here, `impact` lists them)",
            traits.join(", ")
        )?;
    }
    if exact.iter().map(|e| e.uses.len()).sum::<usize>() + unknown.len() > max {
        writeln!(out, "(shortened, use -n for more)")?;
    }
    Ok(())
}

fn ask(
    out: &mut String,
    config: &Config,
    db: &Connection,
    journal: &Connection,
    args: &Args,
) -> Result<Vec<String>> {
    myelin::learn(journal, db, out, args)?;
    let learned = myelin::recall(journal, db, &args.subject)?;
    let mut missing: Option<Vec<String>> = None;
    let mut touched = vec![];
    let mut best = None;
    let mut empty = true;
    if args.code {
        let limit = args.limit.unwrap_or(5);
        let found = search::ask(config, db, &args.subject, false, limit, &learned)?;
        missing = Some(found.missing);
        for h in found.hits {
            empty = false;
            best.get_or_insert((h.path.clone(), h.line));
            touched.push(h.path.clone());
            let name = if h.name.is_empty() {
                String::new()
            } else {
                format!("  {} ({})", h.name, h.kind)
            };
            let summary = if h.summary.is_empty() {
                String::new()
            } else {
                format!(" | {}", shorten(&h.summary, 110))
            };
            writeln!(
                out,
                "  {}:{}{name}{summary}{}",
                h.path,
                h.line,
                myelin::label(h.walks)
            )?;
        }
    }
    if args.docs {
        let limit = args.limit.unwrap_or(3);
        let found = search::ask(config, db, &args.subject, true, limit, &learned)?;
        // A document that says all of it is an answer too.
        if missing.is_none() || found.missing.is_empty() && !found.hits.is_empty() {
            missing = Some(found.missing);
        }
        for h in found.hits {
            empty = false;
            writeln!(
                out,
                "DOC [{}] {}:{} § {} | {}{}",
                date(h.mtime),
                h.path,
                h.line,
                shorten(&h.name, 70),
                shorten(&h.summary, 170),
                myelin::label(h.walks)
            )?;
        }
    }
    if empty {
        writeln!(out, "no match")?;
    }
    myelin::ask_back(out, db, args, &missing.unwrap_or_default())?;
    if args.show
        && let Some((path, line)) = best
    {
        let place = show::around(db, &path, line as usize)?;
        match place {
            Some(p) => {
                show::print_place(out, &p, show::MAX_LINES)?;
            }
            None => {
                show::show(db, out, &path, 40)?;
            }
        }
    }
    Ok(touched)
}

fn status(out: &mut String, config: &Config, db: &Connection) -> Result<()> {
    let count = |q: &str| db.query_row(q, [], |r| r.get::<_, i64>(0));
    writeln!(
        out,
        "{} files ({} from worktrees), {} sections, {} definitions; index {} MB",
        count("SELECT count(*) FROM file")?,
        count("SELECT count(*) FROM file WHERE in_worktree=1")?,
        count("SELECT count(*) FROM section")?,
        count("SELECT count(*) FROM symbol WHERE kind<>'file'")?,
        std::fs::metadata(&config.database)?.len() / 1_000_000
    )?;
    let current = exact::Current::load(db)?.len();
    for a in targets::all(config)
        .iter()
        .filter(|t| t.main.is_none() || exact::names(db).is_ok_and(|n| n.contains(&t.name)))
    {
        let row = db.query_row("SELECT time,(SELECT count(*) FROM exact_file WHERE analysis=name) FROM analysis WHERE name=?1", [&a.name], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        });
        match row {
            Ok((time, files)) => writeln!(
                out,
                "analyzed {} on {}: {files} files",
                a.name,
                date(time * 1_000_000_000)
            )?,
            Err(_) => writeln!(out, "never analyzed: {}", a.name)?,
        }
    }
    writeln!(out, "{current} files are exact right now")?;
    let (runs, seconds) = background::load(db)?;
    writeln!(
        out,
        "background analyses in the last 24 h: {runs}, {} min in total",
        (seconds + 30) / 60
    )?;
    if background::lock(config, Wait::No)?.is_none() {
        writeln!(out, "an analysis is running")?;
    }
    if let Some(error) = std::fs::read_to_string(background::log_path(config))
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        writeln!(
            out,
            "WARNING the last background analysis failed: {}",
            shorten(&error, 300)
        )?;
    }
    Ok(())
}

/// Says what others are doing with these files, and which worktrees have their own version of them.
fn neighbours(
    out: &mut String,
    config: &Config,
    db: &Connection,
    journal: &Connection,
    args: &Args,
    touched: &[String],
) -> Result<()> {
    let mut paths = HashSet::new();
    for path in touched {
        let q = "SELECT main_path FROM file WHERE path=?1";
        paths.extend(
            db.query_row(q, [path], |r| r.get::<_, String>(0))
                .optional()?,
        );
    }
    journal::about(journal, db, out, &paths, &args.agent)?;
    if matches!(args.command.as_str(), "ask" | "grep") {
        return Ok(());
    }
    for repo in &config.repo {
        let trees = branches::active(repo).1;
        // Files this answer is about that a worktree does not have: new here, or deleted there.
        let mut missing: HashMap<&std::path::Path, Vec<&str>> = HashMap::new();
        for path in touched {
            // The tree this answer is from; none if it is the main tree.
            let home = trees.iter().find(|t| {
                let shown = branches::shown_name(repo, t);
                path.strip_prefix(&shown)
                    .is_some_and(|r| r.starts_with('/'))
            });
            let inside = home.map_or(repo.name.clone(), |t| branches::shown_name(repo, t));
            let Some(file) = path.strip_prefix(&inside).and_then(|f| f.strip_prefix('/')) else {
                continue;
            };
            let here = home.map_or(repo.path.as_path(), |t| t.path.as_path());
            for tree in trees.iter().filter(|t| t.path != here) {
                let q = "SELECT known FROM worktree_cache WHERE tree=?1";
                let known: Option<String> = db
                    .query_row(q, [tree.path.to_string_lossy()], |r| r.get(0))
                    .optional()?;
                let known: branches::Known = known
                    .and_then(|k| serde_json::from_str(&k).ok())
                    .unwrap_or_default();
                if here.join(file).is_file() && !tree.path.join(file).exists() {
                    match known.deleted(file) {
                        Some(_)
                            if home
                                .is_some_and(|h| branches::contains(repo, &h.head, &tree.head)) => {
                        }
                        Some(time) => writeln!(
                            out,
                            "DELETED in {}: {file} ({})",
                            branches::shown_name(repo, tree),
                            if time == 0 {
                                "not committed yet".to_string()
                            } else {
                                format!("not merged, {}", journal::age(time as i64))
                            }
                        )?,
                        None => missing.entry(&tree.path).or_default().push(file),
                    }
                    continue;
                }
                let Some((time, uncommitted)) = known.change(file) else {
                    continue;
                };
                // Committed work matters before a change, not for reading; and not if this tree already has it.
                if !uncommitted
                    && (args.command != "impact"
                        || home.is_some_and(|h| branches::contains(repo, &h.head, &tree.head)))
                    || std::fs::read(tree.path.join(file)).ok()
                        == std::fs::read(here.join(file)).ok()
                {
                    continue;
                }
                let state = if uncommitted {
                    "being edited, not committed yet"
                } else {
                    "committed, not merged"
                };
                writeln!(
                    out,
                    "ANOTHER VERSION of {file} is in {} ({state}, {})",
                    branches::shown_name(repo, tree),
                    journal::age(time as i64)
                )?;
            }
        }
        for tree in &trees {
            let Some(files) = missing.get(tree.path.as_path()) else {
                continue;
            };
            // Git still lists what was deleted without telling it.
            let args = [&["ls-files", "--"], &files[..]].concat();
            for file in branches::git(&tree.path, &args).unwrap_or_default().lines() {
                writeln!(
                    out,
                    "DELETED in {}: {file} (not committed yet)",
                    branches::shown_name(repo, tree)
                )?;
            }
        }
    }
    Ok(())
}

/// Commands that take milliseconds and may be answered by any process.
pub fn is_question(command: &str) -> bool {
    matches!(
        command,
        "ask"
            | "uses"
            | "show"
            | "impact"
            | "grep"
            | "status"
            | "doing"
            | "tried"
            | "done"
            | "notes"
            | "proof"
            | "report"
            | "learned"
            | "forget"
    )
}

pub fn answer(
    config: &Config,
    db: &Connection,
    journal: &mut Connection,
    args: &Args,
    report: &index::Report,
) -> Result<Answer> {
    let mut out = String::new();
    let mut touched = vec![];
    match args.command.as_str() {
        "ask" => touched = ask(&mut out, config, db, journal, args)?,
        "uses" => {
            let max = args.limit.unwrap_or(20);
            print_uses(&mut out, config, db, &args.subject, max)?;
        }
        "show" => {
            let max = args.limit.unwrap_or(show::MAX_LINES);
            touched = show::show(db, &mut out, &args.subject, max)?;
        }
        "impact" => {
            let max = args.limit.unwrap_or(30);
            touched = impact::impact(config, db, &mut out, &args.subject, max)?;
        }
        "grep" => {
            let max = args.limit.unwrap_or(40);
            touched = grep::grep(config, db, &mut out, args, max)?;
        }
        "doing" | "tried" => {
            let new = journal::New {
                kind: &args.command,
                agent: &args.agent,
                text: &args.subject,
                files: &args.files,
                hours: args.hours,
                dir: &args.dir,
            };
            journal::add(config, db, journal, &mut out, &new)?;
        }
        "done" => {
            let closed = journal::close(journal, &args.agent)?;
            writeln!(out, "{closed} notes closed")?;
        }
        "notes" => {
            let max = args.limit.unwrap_or(20);
            journal::list(journal, db, &mut out, &args.subject, max)?;
        }
        "proof" => {
            let max = args.limit.unwrap_or(5);
            proof::list(journal, &mut out, &args.subject, max)?;
        }
        "report" => {
            proof::report(journal, &args.agent, &args.subject, &args.commit)?;
            writeln!(out, "noted as a report")?;
        }
        "learned" => {
            let max = args.limit.unwrap_or(20);
            myelin::list(journal, &mut out, &args.subject, max)?;
        }
        "forget" => myelin::forget(journal, &mut out, &args.subject)?,
        "status" => status(&mut out, config, db)?,
        _ => {}
    }
    let files = touched.clone();
    if !touched.is_empty() {
        touched.sort_unstable();
        touched.dedup();
        neighbours(&mut out, config, db, journal, args, &touched)?;
    }
    for w in &report.warnings {
        writeln!(out, "WARNING {w}")?;
    }
    if report.updated + report.removed > 0 || matches!(args.command.as_str(), "refresh" | "status")
    {
        writeln!(
            out,
            "({} files updated, {} removed, {} ms)",
            report.updated, report.removed, report.ms
        )?;
    }
    Ok(Answer { text: out, files })
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::date(0), "1970-01-01");
        assert_eq!(super::date(1_709_164_800_000_000_000), "2024-02-29");
        assert_eq!(super::date(1_798_070_400_000_000_000), "2026-12-24");
    }
}
