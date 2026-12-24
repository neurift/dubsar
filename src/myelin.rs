//! What the agents teach by asking. In a brain, a path that is used often gets a thicker coat of myelin and carries
//! signals faster; here a question that led somewhere leads there faster the next time.
//!
//! Two things are learned, both only from what an agent did or said, never guessed from the text:
//! * *meanings*: an agent says which words this project uses for its own (`hair=saç`); from then on they are one word
//!   for everybody.
//! * *paths*: after a question an agent opened a file; similar questions lean towards that file, more with every walk.
//!
//! A search engine cannot know that two words mean the same. The agents asking it do, so it asks them.
use crate::answer::Args;
use crate::journal::now;
use crate::{search, text};
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::fmt::Write;

/// An answer counts as the end of a question only this long.
const WALK_SECONDS: i64 = 15 * 60;
/// Two questions closer than this, with nothing between them, are taken as one asked twice.
const AGAIN_SECONDS: i64 = 4 * 60;
/// After this time an unused path is worth half.
const HALF_LIFE: f64 = 120.0 * 86_400.0;
/// Below this share of common words two questions are about different things.
const SIMILAR: f64 = 0.45;
const MOST_MEANINGS: usize = 6;

/// What is known about the words of one question.
#[derive(Default)]
pub struct Learned {
    /// word of the question -> words the project uses for it
    pub meanings: HashMap<String, Vec<String>>,
    pub paths: HashMap<String, Trodden>,
}

/// How much earlier questions speak for a file.
#[derive(Default, Clone, Copy)]
pub struct Trodden {
    /// 0..1: how similar the questions were, how often they led there and how long ago
    pub strength: f64,
    /// How often the most used of these paths was walked.
    pub walks: i64,
}

/// The same word, perhaps inflected.
fn same(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let common = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    let (n, m) = (a.chars().count(), b.chars().count());
    let short = n.min(m);
    short >= 4 && common + 1 >= short.max(4) && n.abs_diff(m) <= 5
}

/// Words of a question that carry meaning, folded and once each.
fn words(question: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for (word, compound) in search::question_words(question) {
        if !compound && word.chars().count() > 1 {
            out.push(word);
        }
    }
    out
}

fn meanings(journal: &Connection, words: &[String]) -> Result<HashMap<String, Vec<String>>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let mut q =
        journal.prepare_cached("SELECT word,other FROM meaning ORDER BY said DESC,time DESC")?;
    let known: Vec<(String, String)> = q
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for word in words {
        for (_, other) in known.iter().filter(|(w, _)| same(w, word)) {
            let list = out.entry(word.clone()).or_default();
            if list.len() < MOST_MEANINGS && !list.contains(other) {
                list.push(other.clone());
            }
        }
    }
    Ok(out)
}

/// How rare a word is in the index: rare ones say more about what a question is about.
fn rarity(db: &Connection, word: &str) -> Result<f64> {
    let total: f64 = db.query_row("SELECT coalesce(sum(sections),0)+1 FROM total", [], |r| {
        r.get(0)
    })?;
    let used: i64 = db
        .prepare_cached(
            "SELECT count(*) FROM posting WHERE word=(SELECT id FROM word WHERE word=?1)",
        )?
        .query_row([word], |r| r.get(0))?;
    Ok((1.0 + total / (used as f64 + 5.0)).ln())
}

/// What earlier questions teach about this one.
pub fn recall(journal: &Connection, db: &Connection, question: &str) -> Result<Learned> {
    let words = words(question);
    let mut out = Learned {
        meanings: meanings(journal, &words)?,
        ..Default::default()
    };
    if words.len() < 2 {
        return Ok(out);
    }
    let weights: Vec<f64> = words.iter().map(|w| rarity(db, w)).collect::<Result<_>>()?;
    let total: f64 = weights.iter().sum();
    let mut q = journal.prepare_cached("SELECT words,path,walks,time FROM path")?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    for row in rows {
        let (old, path, walks, time) = row?;
        let old: Vec<&str> = old.split(' ').collect();
        let fits = |w: &String| {
            old.iter().any(|o| same(o, w))
                || out
                    .meanings
                    .get(w)
                    .is_some_and(|m| m.iter().any(|x| old.iter().any(|o| same(o, x))))
        };
        let (mut common, mut count) = (0.0, 0);
        for (w, weight) in words.iter().zip(&weights) {
            if fits(w) {
                common += weight;
                count += 1;
            }
        }
        // One shared word is a coincidence, not the same question.
        if count < 2 {
            continue;
        }
        let share = common / total * (count as f64 / old.len().max(count) as f64).sqrt();
        if share < SIMILAR {
            continue;
        }
        let trodden = 1.0 - 0.4f64.powi(walks.min(30) as i32);
        let fresh = 0.5f64.powf((now() - time).max(0) as f64 / HALF_LIFE);
        let strength = share * trodden * fresh;
        let best = out.paths.entry(path).or_default();
        best.strength = best.strength.max(strength);
        best.walks = best.walks.max(walks);
    }
    Ok(out)
}

/// `hair=saç, flicker=titreme yanıp` -> pairs of single folded words.
fn parse(means: &str) -> Result<Vec<(String, String)>> {
    let mut out = vec![];
    for part in means
        .split([',', ';', '\n'])
        .filter(|p| !p.trim().is_empty())
    {
        let Some((word, others)) = part.split_once('=') else {
            bail!("`{}` is not of the form word=other word", part.trim());
        };
        let word: Vec<String> = words(word);
        let [word] = &word[..] else {
            bail!("`{}` has to be one word in front of the =", part.trim());
        };
        for other in words(others).into_iter().take(MOST_MEANINGS) {
            if other != *word {
                out.push((word.clone(), other));
            }
        }
    }
    Ok(out)
}

/// Takes down what an agent says its words mean here. Only words the project really uses are kept: anything else
/// would never find something, and nobody would notice.
pub fn learn(journal: &Connection, db: &Connection, out: &mut String, args: &Args) -> Result<()> {
    if args.means.trim().is_empty() {
        return Ok(());
    }
    let (mut new, mut unknown) = (vec![], vec![]);
    for (word, other) in parse(&args.means)? {
        if !search::is_used(db, &other)? {
            unknown.push(other);
            continue;
        }
        let known = journal.execute(
            "INSERT INTO meaning(word,other,agent,time,said) VALUES(?1,?2,?3,?4,1)
             ON CONFLICT(word,other) DO UPDATE SET said=said+1,time=excluded.time",
            params![word, other, args.agent, now()],
        )?;
        if known > 0 {
            new.push(format!("{word}={other}"));
        }
    }
    if !new.is_empty() {
        writeln!(out, "LEARNED for everybody: {}", new.join(", "))?;
    }
    if !unknown.is_empty() {
        writeln!(
            out,
            "NOT LEARNED, this project never uses: {}",
            unknown.join(", ")
        )?;
    }
    Ok(())
}

/// The questions that led to what this agent opens now: the last one, and the ones asked in other words right before.
fn questions(usage: &Connection, agent: &str) -> Result<Vec<String>> {
    let mut q = usage.prepare_cached(
        "SELECT command,subject,time FROM event WHERE agent=?1 AND time>=?2 ORDER BY id DESC LIMIT 12",
    )?;
    let rows = q.query_map(params![agent, now() - WALK_SECONDS], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let (mut out, mut opened, mut last) = (vec![], 0, None);
    for row in rows {
        let (command, subject, time) = row?;
        match (command.as_str(), last) {
            ("ask", Some(later)) if later - time > AGAIN_SECONDS => break,
            ("ask", _) => {
                last = Some(time);
                out.push(subject);
            }
            // Something was opened between two questions, so the older one had its answer.
            (_, Some(_)) => break,
            // The second file opened after a question still belongs to it, the tenth does not.
            ("show" | "impact", None) => {
                opened += 1;
                if opened >= 2 {
                    return Ok(vec![]);
                }
            }
            _ => {}
        }
    }
    out.truncate(3);
    Ok(out)
}

/// An agent opened something: if it had asked before, the question led here. Without a name nobody can say whose
/// question it was, so nothing is learned. Called before the opening itself is written down.
pub fn walk(
    usage: &Connection,
    journal: &Connection,
    db: &Connection,
    args: &Args,
    files: &[String],
) -> Result<()> {
    if args.agent.is_empty() || !matches!(args.command.as_str(), "show" | "impact") {
        return Ok(());
    }
    // A name that is in many files does not say which one was meant.
    let Some(file) = files.first().filter(|f| files.iter().all(|g| g == *f)) else {
        return Ok(());
    };
    let path: Option<String> = db
        .query_row("SELECT main_path FROM file WHERE path=?1", [file], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(path) = path else {
        return Ok(());
    };
    for question in questions(usage, &args.agent)? {
        let mut words = words(&question);
        if words.len() < 2 {
            continue; // a name leads where it is defined; there is nothing to learn
        }
        words.sort_unstable();
        // The same agent opening it again a moment later is not a second walk.
        journal.execute(
            "INSERT INTO path(words,path,agent,time,walks) VALUES(?1,?2,?3,?4,1)
             ON CONFLICT(words,path) DO UPDATE SET walks=walks+(time<excluded.time-900 OR agent<>excluded.agent),
               time=excluded.time,agent=excluded.agent",
            params![words.join(" "), path, args.agent, now()],
        )?;
    }
    Ok(())
}

/// Says that a hit is there out of habit, so that nobody takes it for a match of the words.
pub fn label(walks: i64) -> String {
    match walks {
        0 => String::new(),
        1 => "  <- LEARNED: a question like this led here once; check that it fits".into(),
        n => format!("  <- LEARNED: questions like this led here {n} times; check that it fits"),
    }
}

/// Asks the agent for what no search can know, and only when it matters.
pub fn ask_back(out: &mut String, db: &Connection, args: &Args, missing: &[String]) -> Result<()> {
    if missing.is_empty() {
        return Ok(());
    }
    let missing = &missing[..missing.len().min(5)];
    let language =
        search::language(db)?.map_or(String::new(), |l| format!(" Comments here are mostly {l}."));
    writeln!(
        out,
        "WEAK: nothing here fits all of the question; missing: {}.{language}",
        missing.join(", ")
    )?;
    for word in missing {
        let close = search::close_words(db, word)?;
        if !close.is_empty() {
            writeln!(
                out,
                "  `{word}` is never used here; written almost the same: {}",
                close.join(", ")
            )?;
        }
    }
    let example: Vec<String> = missing.iter().map(|w| format!("{w}=?")).collect();
    writeln!(
        out,
        "  If you know what this project may call them, ask once more with {} \"{}\" (command line: --means). What fits is learned for everybody.",
        if args.means.is_empty() {
            "means"
        } else {
            "other means"
        },
        example.join(", ")
    )?;
    Ok(())
}

/// Everything learned, for programs: words with their meanings, and the paths walked most.
pub fn all(journal: &Connection) -> Result<serde_json::Value> {
    let words: Vec<serde_json::Value> = journal
        .prepare("SELECT word,group_concat(other,', '),max(time) FROM meaning GROUP BY word ORDER BY 3 DESC LIMIT 200")?
        .query_map([], |r| {
            Ok(serde_json::json!({"word": r.get::<_, String>(0)?, "means": r.get::<_, String>(1)?}))
        })?
        .collect::<Result<_, _>>()?;
    let paths: Vec<serde_json::Value> = journal
        .prepare("SELECT words,path,walks,time FROM path ORDER BY walks DESC,time DESC LIMIT 60")?
        .query_map([], |r| {
            Ok(
                serde_json::json!({"words": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?,
                "walks": r.get::<_, i64>(2)?, "time": r.get::<_, i64>(3)?}),
            )
        })?
        .collect::<Result<_, _>>()?;
    let count = |q: &str| journal.query_row(q, [], |r| r.get::<_, i64>(0));
    Ok(serde_json::json!({"words": words, "paths": paths,
        "word_count": count("SELECT count(DISTINCT word) FROM meaning")?, "path_count": count("SELECT count(*) FROM path")?}))
}

/// Everything learned, or what mentions `word`.
pub fn list(journal: &Connection, out: &mut String, word: &str, max: usize) -> Result<()> {
    let word = text::fold(word.trim());
    let mut q = journal.prepare(
        "SELECT word||' = '||group_concat(other,', '),max(time) FROM meaning
         WHERE instr(word,?1) OR instr(other,?1) GROUP BY word ORDER BY 2 DESC LIMIT ?2",
    )?;
    let rows = q.query_map(params![word, max as i64], |r| r.get::<_, String>(0))?;
    let mut empty = true;
    for row in rows {
        empty = false;
        writeln!(out, "  {}", row?)?;
    }
    let mut q = journal.prepare(
        "SELECT words,path,walks FROM path WHERE instr(words,?1) OR instr(lower(path),?1) ORDER BY walks DESC,time DESC LIMIT ?2",
    )?;
    let rows = q.query_map(params![word, max as i64], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        empty = false;
        let (words, path, walks) = row?;
        writeln!(out, "  [{words}] -> {path} ({walks}x)")?;
    }
    if empty {
        writeln!(out, "nothing learned yet")?;
    }
    Ok(())
}

/// Removes what was learned about a word, for when an agent taught something wrong.
pub fn forget(journal: &Connection, out: &mut String, word: &str) -> Result<()> {
    let word = text::fold(word.trim());
    let meanings = journal.execute("DELETE FROM meaning WHERE word=?1 OR other=?1", [&word])?;
    let paths = journal.execute(
        "DELETE FROM path WHERE instr(' '||words||' ',' '||?1||' ')",
        [&word],
    )?;
    writeln!(
        out,
        "forgot {meanings} meanings and {paths} paths with `{word}`"
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflected_words_are_the_same_and_short_ones_are_not() {
        for (a, b) in [
            ("shadow", "shadows"),
            ("golge", "golgesi"),
            ("sac", "sac"),
            ("render", "rendering"),
        ] {
            assert!(same(a, b), "{a} {b}");
        }
        for (a, b) in [
            ("sac", "sacma"),
            ("run", "runtime"),
            ("shadow", "shape"),
            ("light", "lightningstrike"),
        ] {
            assert!(!same(a, b), "{a} {b}");
        }
    }

    #[test]
    fn meanings_are_read_strictly() {
        let pairs = parse("hair=saç; Flicker = titreme yanıp,").unwrap();
        let pairs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("hair", "sac"),
                ("flicker", "titreme"),
                ("flicker", "yanip")
            ]
        );
        assert!(parse("hair").is_err());
        assert!(parse("two words=saç").is_err());
    }
}
