//! What was asked, how long it took and how much reading it spared. Only counted, never needed: if it cannot be
//! written, the answer is still given. It lives in its own file, so that questions never wait for the journal.
use crate::answer::Args;
use crate::config::Config;
use crate::journal::now;
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS event(id INTEGER PRIMARY KEY, time INTEGER NOT NULL, command TEXT NOT NULL, agent TEXT NOT NULL,
  subject TEXT NOT NULL, us INTEGER NOT NULL, bytes INTEGER NOT NULL, paths TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS event_time ON event(time);
CREATE TABLE IF NOT EXISTS instead(event INTEGER NOT NULL, path TEXT NOT NULL, whole INTEGER NOT NULL, PRIMARY KEY(event, path)) WITHOUT ROWID;
";
const DAYS: i64 = 90;
/// Agents read long files in parts, so a file never counts for more than about one such part (25 000 tokens).
const MOST: i64 = 100_000;
/// Bytes per token; a common rule of thumb for code.
pub const TOKEN: i64 = 4;

pub fn path(config: &Config) -> PathBuf {
    config.database.with_extension("usage.db")
}

pub fn open(config: &Config) -> Result<Connection> {
    let db = Connection::open(path(config))?;
    db.busy_timeout(Duration::from_millis(300))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 0 {
        db.execute_batch(SCHEMA)?;
        db.pragma_update(None, "user_version", 1)?;
        db.execute(
            "DELETE FROM instead WHERE event IN (SELECT id FROM event WHERE time<?1)",
            [now() - DAYS * 86_400],
        )?;
    }
    Ok(db)
}

/// Files whose code is in the answer: `path:12-40 name` at the start of a line.
fn printed<'a>(text: &str, touched: &'a [String]) -> Vec<&'a String> {
    touched
        .iter()
        .filter(|p| {
            text.lines().any(|l| {
                l.strip_prefix(p.as_str())
                    .and_then(|r| r.strip_prefix(':'))
                    .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
            })
        })
        .collect()
}

/// Writes one question down. `touched`: the files the answer is about, best first.
pub fn note(
    usage: &Connection,
    index: &Connection,
    args: &Args,
    text: &str,
    touched: &[String],
    took: Duration,
) -> Result<()> {
    if args.command == "status" {
        return Ok(());
    }
    let subject: String = args.subject.chars().take(160).collect();
    let paths: Vec<&str> = touched.iter().take(6).map(String::as_str).collect();
    let tx = usage.unchecked_transaction()?;
    tx.prepare_cached(
        "INSERT INTO event(time,command,agent,subject,us,bytes,paths) VALUES(?1,?2,?3,?4,?5,?6,?7)",
    )?
    .execute(params![
        now(),
        args.command,
        args.agent,
        subject,
        took.as_micros() as i64,
        text.len() as i64,
        paths.join("\n")
    ])?;
    let id = tx.last_insert_rowid();
    if args.command == "show" || args.command == "ask" && args.show {
        for path in printed(text, touched) {
            let size: i64 = index
                .prepare_cached("SELECT size FROM file WHERE path=?1")?
                .query_row([path], |r| r.get(0))?;
            tx.prepare_cached("INSERT OR IGNORE INTO instead VALUES(?1,?2,?3)")?
                .execute(params![id, path, size.min(MOST)])?;
        }
    }
    if id % 500 == 0 {
        let old = now() - DAYS * 86_400;
        tx.execute(
            "DELETE FROM instead WHERE event IN (SELECT id FROM event WHERE time<?1)",
            [old],
        )?;
        tx.execute("DELETE FROM event WHERE time<?1", [old])?;
    }
    tx.commit()?;
    Ok(())
}

#[derive(Serialize, Default, Debug, PartialEq)]
pub struct Totals {
    pub questions: i64,
    /// Half of the answers were faster than this.
    pub median_us: i64,
    pub answered_tokens: i64,
    /// Tokens not read because the part that mattered was shown instead of the whole file.
    pub saved_tokens: i64,
}

/// (bytes of whole files, bytes of the answers that replaced them) by `bucket` seconds.
/// An agent that opened a file once has seen it, so a file counts once per agent and hour.
fn instead(usage: &Connection, since: i64, bucket: i64, shift: i64) -> Result<BTreeMap<i64, i64>> {
    let mut out: BTreeMap<i64, i64> = BTreeMap::new();
    let mut whole = usage.prepare_cached(
        "SELECT (min(e.time)+?3)/?2,max(i.whole) FROM instead i JOIN event e ON e.id=i.event WHERE e.time>=?1
         GROUP BY e.agent,i.path,e.time/3600",
    )?;
    let rows = whole.query_map([since, bucket, shift], |r| Ok((r.get(0)?, r.get(1)?)))?;
    for row in rows {
        let (at, bytes): (i64, i64) = row?;
        *out.entry(at).or_default() += bytes;
    }
    let mut answers = usage.prepare_cached(
        "SELECT (time+?3)/?2,sum(bytes) FROM event WHERE time>=?1 AND id IN (SELECT event FROM instead) GROUP BY 1",
    )?;
    let rows = answers.query_map([since, bucket, shift], |r| Ok((r.get(0)?, r.get(1)?)))?;
    for row in rows {
        let (at, bytes): (i64, i64) = row?;
        *out.entry(at).or_default() -= bytes;
    }
    Ok(out)
}

pub fn totals(usage: &Connection, since: i64) -> Result<Totals> {
    let (questions, bytes): (i64, i64) = usage.query_row(
        "SELECT count(*),coalesce(sum(bytes),0) FROM event WHERE time>=?1",
        [since],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let median_us = usage.query_row(
        "SELECT coalesce((SELECT us FROM event WHERE time>=?1 ORDER BY us LIMIT 1 OFFSET ?2),0)",
        [since, questions / 2],
        |r| r.get(0),
    )?;
    Ok(Totals {
        questions,
        median_us,
        answered_tokens: bytes / TOKEN,
        saved_tokens: instead(usage, since, i64::MAX, 0)?.values().sum::<i64>() / TOKEN,
    })
}

/// Tokens saved on each of the last `days` days, oldest first. `shift`: seconds the asker's clock is ahead of UTC.
pub fn saved_by_day(usage: &Connection, days: i64, shift: i64) -> Result<Vec<i64>> {
    let today = (now() + shift) / 86_400;
    let first = today - days + 1;
    let found = instead(usage, first * 86_400 - shift, 86_400, shift)?;
    Ok((first..=today)
        .map(|d| found.get(&d).copied().unwrap_or(0) / TOKEN)
        .collect())
}

#[derive(Serialize)]
pub struct Event {
    pub id: i64,
    pub time: i64,
    pub command: String,
    pub agent: String,
    pub subject: String,
    pub us: i64,
    pub paths: Vec<String>,
}

/// The newest questions after `after`, oldest first.
pub fn events(usage: &Connection, after: i64, max: usize) -> Result<Vec<Event>> {
    let mut q = usage.prepare_cached(
        "SELECT id,time,command,agent,subject,us,paths FROM event WHERE id>?1 ORDER BY id DESC LIMIT ?2",
    )?;
    let mut out: Vec<Event> = q
        .query_map([after, max as i64], |r| {
            Ok(Event {
                id: r.get(0)?,
                time: r.get(1)?,
                command: r.get(2)?,
                agent: r.get(3)?,
                subject: r.get(4)?,
                us: r.get(5)?,
                paths: r.get::<_, String>(6)?.lines().map(String::from).collect(),
            })
        })?
        .collect::<Result<_, _>>()?;
    out.reverse();
    Ok(out)
}

/// Agent -> (questions, last time) since a moment.
pub fn by_agent(usage: &Connection, since: i64) -> Result<Vec<(String, i64, i64)>> {
    Ok(usage
        .prepare_cached(
            "SELECT agent,count(*),max(time) FROM event WHERE time>=?1 GROUP BY agent ORDER BY 3 DESC",
        )?
        .query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_counts_once_and_answers_are_taken_off() {
        let usage = Connection::open_in_memory().unwrap();
        usage.execute_batch(SCHEMA).unwrap();
        let index = Connection::open_in_memory().unwrap();
        index
            .execute_batch("CREATE TABLE file(path TEXT, size INTEGER); INSERT INTO file VALUES('a.rs',40000),('b.rs',9000000);")
            .unwrap();
        let ask = |command: &str, agent: &str, path: &str, text: &str| {
            let args = Args {
                command: command.into(),
                agent: agent.into(),
                ..Default::default()
            };
            let took = Duration::from_micros(5);
            note(&usage, &index, &args, text, &[path.to_string()], took).unwrap();
        };
        let code = format!("a.rs:1-9  x (function)\n{}", "x".repeat(3977));
        ask("show", "ada", "a.rs", &code);
        ask("show", "ada", "a.rs", &code);
        // an outline and a list of places are not the code
        ask("show", "ada", "a.rs", "a.rs: 90 lines, 3 parts\n");
        ask("ask", "ada", "a.rs", "  a.rs:3  x (function)\n");
        let saved = |t: Totals| t.saved_tokens;
        assert_eq!(saved(totals(&usage, 0).unwrap()), (40_000 - 2 * 4000) / 4);
        // somebody else has not seen it; a huge file counts as one part
        ask("show", "ben", "b.rs", "b.rs:7-7  y (function)\n");
        let all = totals(&usage, 0).unwrap();
        assert_eq!((all.questions, all.median_us), (5, 5));
        assert_eq!(all.saved_tokens, (32_000 + 100_000 - 23) / 4);
        assert_eq!(saved_by_day(&usage, 3, 0).unwrap()[2], all.saved_tokens);
        assert_eq!(events(&usage, 3, 9).unwrap().len(), 2);
    }
}
