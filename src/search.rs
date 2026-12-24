//! Question -> the most relevant files and sections.
//! Score = BM25 x how much of the question is covered x file weight; an exact definition always wins.
use crate::config::Config;
use crate::index::DOC_ID;
use crate::myelin::Learned;
use crate::{parse, text};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};

/// English and Turkish words that carry no meaning in a question (folded).
const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "do", "does", "for", "how", "in", "is", "of", "on", "or", "the", "to",
    "what", "when", "where", "which", "who", "why", "bir", "bu", "cok", "da", "de", "en", "gibi",
    "hangi", "icin", "ile", "kim", "mi", "mu", "nasil", "ne", "nerede", "nereye", "o", "olacak",
    "olan", "su", "var", "ve", "yok",
];
/// How many further sections of a file add a little to its best one.
const EXTRA_SECTIONS: usize = 3;
/// What a matching commit message is worth next to a match in the code itself.
const COMMIT_SHARE: f64 = 1.3;

/// Bonus of a file that defines two neighbouring words of the question as one name.
const PAIR_BONUS: f64 = 0.2;
/// Similarity of a word an agent said means the same here.
const MEANT: f64 = 0.8;
/// Bonus of a file that earlier questions like this one led to, for a path as well trodden as can be.
const PATH_BONUS: f64 = 1.5;
/// Below this share of the question in the best place, the answer is probably not what was meant.
const WEAK: f64 = 0.45;
/// From this share on the words alone are a full answer, and no learned path takes its first place.
const FITS: f64 = 0.8;
/// Where the words have an answer that is not weak, a path adds at most this share of the best score, however often
/// it was walked: a file needs some of the words too to come first.
const HABIT: f64 = 0.9;

/// Chosen by measuring (`examples/evaluate.rs`), separately for code and documents: in code a word that is
/// there at all matters more than how often it is repeated.
struct Ranking {
    /// BM25 saturation: low = repetition counts little
    saturation: f64,
    /// Score left when almost none of the question is covered, and how sharply coverage counts.
    uncovered: f64,
    coverage_power: f64,
    /// Similarity of words that only share their beginning.
    same_stem: f64,
    /// Weight of an identifier found as a whole.
    compound: f64,
    extra_share: f64,
}

const CODE: Ranking = Ranking {
    saturation: 0.45,
    uncovered: 0.27,
    coverage_power: 1.3,
    same_stem: 0.4,
    compound: 1.4,
    extra_share: 0.2,
};
const DOCS: Ranking = Ranking {
    saturation: 1.2,
    uncovered: 0.25,
    coverage_power: 1.0,
    same_stem: 0.65,
    compound: 1.6,
    extra_share: 0.12,
};

pub struct Hit {
    pub path: String,
    pub line: i64,
    pub name: String,
    pub kind: String,
    pub summary: String,
    pub mtime: i64,
    pub score: f64,
    /// How often earlier questions like this one led here; 0: found by its words alone.
    pub walks: i64,
}

/// One word of the question.
#[derive(Default)]
struct Term {
    /// indexed word id -> similarity (1 = identical)
    matches: HashMap<i64, f64>,
    /// What to look for when picking the line to show from a document.
    stems: Vec<String>,
}

fn word_id(db: &Connection, word: &str) -> Result<Option<i64>> {
    Ok(db
        .prepare_cached("SELECT id FROM word WHERE word=?1")?
        .query_row([word], |r| r.get(0))
        .optional()?)
}

/// Finds indexed words close to `word`. Inflection mostly changes the end of a word (always so in Turkish),
/// so candidates share its first five letters and similarity is the length of the common beginning.
fn expand(rank: &Ranking, db: &Connection, word: &str) -> Result<Term> {
    let n = word.chars().count();
    let stem: String = word.chars().take(n.min(5)).collect();
    let mut term = Term {
        stems: vec![stem.clone()],
        ..Default::default()
    };
    if n < 3 {
        term.matches.extend(word_id(db, word)?.map(|id| (id, 1.0)));
        return Ok(term);
    }
    let mut q = db.prepare_cached("SELECT id,word FROM word WHERE word>=?1 AND word<?2")?;
    let rows = q.query_map(params![stem, format!("{stem}\u{10ffff}")], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, other) = row?;
        let m = other.chars().count();
        let common = word
            .chars()
            .zip(other.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let similarity = if common == n && m == n {
            1.0
        } else if other.contains('_') {
            continue; // a compound only matches as a whole; its parts are indexed on their own
        } else if common == n || common == m {
            0.8 * (n.min(m) as f64 / n.max(m) as f64).sqrt()
        } else if n - common <= 5 && m - common <= 5 {
            rank.same_stem * common as f64 / n.max(m) as f64
        } else {
            continue;
        };
        term.matches.insert(id, similarity);
    }
    Ok(term)
}

fn question_terms(
    rank: &Ranking,
    config: &Config,
    db: &Connection,
    words: &[(String, bool)],
    learned: &Learned,
) -> Result<Vec<Term>> {
    let mut terms = vec![];
    for (word, compound) in words {
        if *compound {
            terms.push(Term {
                matches: word_id(db, word)?
                    .map(|id| (id, rank.compound))
                    .into_iter()
                    .collect(),
                stems: vec![word.clone()],
            });
            continue;
        }
        let mut term = expand(rank, db, word)?;
        for (key, synonyms) in &config.synonyms {
            let similarity = if word == key {
                0.7
            } else if key.len() >= 4
                && word
                    .strip_prefix(key.as_str())
                    .is_some_and(|suffix| suffix.len() <= 5)
            {
                0.6
            } else {
                continue;
            };
            for s in synonyms.split_whitespace() {
                if let Some(id) = word_id(db, s)? {
                    term.matches.entry(id).or_insert(similarity);
                }
            }
        }
        for other in learned.meanings.get(word).into_iter().flatten() {
            for (id, similarity) in expand(rank, db, other)?.matches {
                let s = term.matches.entry(id).or_default();
                *s = s.max(similarity * MEANT);
            }
            term.stems.push(other.chars().take(5).collect());
        }
        terms.push(term);
    }
    Ok(terms)
}

const MAX_TERMS: usize = 16;

/// Sections with any word of the question, best first.
fn score_sections(
    rank: &Ranking,
    db: &Connection,
    terms: &[Term],
    docs: bool,
) -> Result<Vec<(i64, f64)>> {
    let (low, high) = if docs {
        (DOC_ID, i64::MAX)
    } else {
        (0, DOC_ID)
    };
    let total: i64 = db
        .query_row("SELECT sections FROM total WHERE docs=?1", [docs], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or(0);
    let mut scores: HashMap<i64, (f64, f64)> = HashMap::new(); // (score, idf covered)
    let mut idf_total = 0.0;
    let mut q = db.prepare_cached(
        "SELECT section,tf FROM posting WHERE word=?1 AND section>=?2 AND section<?3",
    )?;
    for term in terms {
        let mut tf: HashMap<i64, f64> = HashMap::new();
        for (word, similarity) in &term.matches {
            for row in q.query_map([*word, low, high], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })? {
                let (section, n) = row?;
                *tf.entry(section).or_default() += n as f64 / 100.0 * similarity;
            }
        }
        let df = tf.len() as f64;
        let idf = (1.0 + (total as f64 - df + 0.5).max(0.0) / (df + 0.5)).ln();
        if df == 0.0 {
            continue; // a word nobody uses says nothing about any section
        }
        idf_total += idf;
        for (section, f) in tf {
            let s = scores.entry(section).or_default();
            s.0 += idf * f * 2.2 / (f + rank.saturation);
            s.1 += idf * (f * 1.5).min(1.0);
        }
    }
    let mut out: Vec<(i64, f64)> = scores
        .into_iter()
        .map(|(id, (score, covered))| {
            let coverage = (covered / idf_total.max(1e-9)).powf(rank.coverage_power);
            (
                id,
                score * (rank.uncovered + (1.0 - rank.uncovered) * coverage),
            )
        })
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out.truncate(1500);
    Ok(out)
}

/// Main-tree paths that have a newer copy in a worktree: the main copy is hidden.
pub fn superseded(db: &Connection) -> Result<HashSet<String>> {
    Ok(db
        .prepare_cached("SELECT main_path FROM file WHERE in_worktree=1")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

struct Definition {
    line: i64,
    name: String,
    kind: String,
    /// Share of the best score added to the file.
    bonus: f64,
}

/// Files that define a name written in the question. Parts of a compound do not count: asking for
/// `GameInput` is not asking for `input`.
fn definitions(
    db: &Connection,
    question: &str,
    words: &[(String, bool)],
) -> Result<HashMap<i64, Definition>> {
    let single_name = text::identifiers(question).count() == 1;
    let mut out: HashMap<i64, Definition> = HashMap::new();
    // Within a file a real definition replaces a member, and a member the file name itself.
    let mut q = db.prepare_cached(
        "SELECT file,line,name,kind,folded FROM symbol WHERE folded>=?1 AND folded<?2
         ORDER BY CASE kind WHEN 'file' THEN 0 WHEN 'field' THEN 1 WHEN 'variant' THEN 1 ELSE 2 END, line DESC",
    )?;
    let mut find = |from: &str, to: &str, bonus: f64, fits: &dyn Fn(&str) -> bool| -> Result<()> {
        let rows = q.query_map([from, to], |r| {
            let kind: String = r.get(3)?;
            let share = if matches!(kind.as_str(), "field" | "variant") {
                0.5
            } else {
                1.0
            };
            let d = Definition {
                line: r.get(1)?,
                name: r.get(2)?,
                kind,
                bonus: bonus * share,
            };
            Ok((r.get(0)?, d, r.get::<_, String>(4)?))
        })?;
        for row in rows {
            let (file, d, folded) = row?;
            if fits(&folded) && out.get(&file).is_none_or(|old| old.bonus <= d.bonus) {
                out.insert(file, d);
            }
        }
        Ok(())
    };
    for (word, compound) in words {
        if *compound || single_name && words.len() == 1 {
            find(word, &format!("{word}\0"), 1.0, &|_| true)?;
        }
    }
    // "speed limit" in a question is often one name in the code: `speed_limit`, `SpeedLimit`. The last word may be
    // inflected, so its beginning is enough.
    for pair in words.windows(2).filter(|p| !p[0].1 && !p[1].1) {
        let (a, b) = (&pair[0].0, &pair[1].0);
        let stem: String = b.chars().take(5).collect();
        for start in [format!("{a}_"), a.clone()] {
            let from = format!("{start}{stem}");
            find(&from, &format!("{from}\u{10ffff}"), PAIR_BONUS, &|name| {
                let rest = &name[start.len()..];
                !rest.contains('_') && rest.len().abs_diff(b.len()) <= 3
            })?;
        }
    }
    Ok(out)
}

/// Everything found in one file, best first.
struct Candidate {
    file: i64,
    code: Vec<Hit>,
    commits: Vec<Hit>,
}

impl Candidate {
    fn combine(self, rank: &Ranking) -> Hit {
        let total = |hits: &[Hit], share: f64| {
            let extra: f64 = hits
                .iter()
                .skip(1)
                .take(EXTRA_SECTIONS)
                .map(|h| h.score)
                .sum();
            hits.first().map_or(0.0, |h| h.score) + extra * share
        };
        let score = total(&self.code, rank.extra_share)
            + COMMIT_SHARE * total(&self.commits, rank.extra_share);
        // The place to open comes from the code; a commit only says which file.
        let best = self
            .code
            .into_iter()
            .chain(self.commits)
            .next()
            .expect("a candidate has at least one hit");
        Hit { score, ..best }
    }
}

/// The words of a question: folded, once each, without those that carry no meaning. (word, is a compound name)
pub fn question_words(question: &str) -> Vec<(String, bool)> {
    let mut words: Vec<(String, bool)> = vec![];
    text::words(question, |word, compound| {
        if !STOP_WORDS.contains(&word.as_str()) && !words.iter().any(|w| w.0 == word) {
            words.push((word, compound));
        }
    });
    words.truncate(MAX_TERMS);
    words
}

/// Is there anything this word would find?
pub fn is_used(db: &Connection, word: &str) -> Result<bool> {
    let mut used = db.prepare_cached("SELECT EXISTS(SELECT 1 FROM posting WHERE word=?1)")?;
    for (id, similarity) in expand(&CODE, db, word)?.matches {
        if similarity >= 0.5 && used.query_row([id], |r| r.get(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Words of the index that differ in one letter or two, if this one is never used.
pub fn close_words(db: &Connection, word: &str) -> Result<Vec<String>> {
    let n = word.chars().count();
    if n < 5 || is_used(db, word)? {
        return Ok(vec![]);
    }
    let start: String = word.chars().take(2).collect();
    let mut q = db.prepare_cached(
        "SELECT w.word,(SELECT count(*) FROM posting WHERE word=w.id) FROM word w WHERE w.word>=?1 AND w.word<?2 AND length(w.word) BETWEEN ?3 AND ?4",
    )?;
    let rows = q.query_map(
        params![
            start,
            format!("{start}\u{10ffff}"),
            n as i64 - 1,
            n as i64 + 1
        ],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )?;
    let mut out = vec![];
    for row in rows {
        let (other, used) = row?;
        let far = distance(word, &other);
        if used > 0 && far <= if n < 8 { 1 } else { 2 } {
            out.push((far, -used, other));
        }
    }
    out.sort();
    Ok(out.into_iter().take(3).map(|x| x.2).collect())
}

/// Letters to change, add, drop or swap with their neighbour.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut rows = vec![(0..=b.len()).collect::<Vec<usize>>()];
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let mut d = (rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]))
                .min(rows[i - 1][j] + 1)
                .min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(rows[i - 2][j - 2] + 1);
            }
            row.push(d);
        }
        rows.push(row);
    }
    rows[a.len()][b.len()]
}

/// Frequent words that give a language away (folded).
const LANGUAGES: &[(&str, [&str; 4])] = &[
    ("English", ["the", "with", "when", "this"]),
    ("Turkish", ["bir", "icin", "degil", "ile"]),
    ("German", ["der", "und", "nicht", "eine"]),
    ("French", ["les", "une", "dans", "pour"]),
    ("Spanish", ["los", "una", "para", "como"]),
];

/// The language most of the comments and commit messages are in.
pub fn language(db: &Connection) -> Result<Option<&'static str>> {
    let mut q = db.prepare_cached(
        "SELECT count(*) FROM posting WHERE word=(SELECT id FROM word WHERE word=?1)",
    )?;
    let mut best = (20, None);
    for (name, words) in LANGUAGES {
        let mut n = 0;
        for w in words {
            n += q.query_row([w], |r| r.get::<_, i64>(0))?;
        }
        if n > best.0 {
            best = (n, Some(*name));
        }
    }
    Ok(best.1)
}

/// How much of the question the best single place of a file has (0..1), and the words the file does not have at all.
fn fit(
    db: &Connection,
    words: &[(String, bool)],
    terms: &[Term],
    hit: Option<i64>,
) -> Result<(f64, Vec<String>)> {
    let mut places = db.prepare_cached(
        "SELECT s.id FROM section s JOIN posting p ON p.section=s.id AND p.word=?1 WHERE s.file=?2",
    )?;
    let mut used = db.prepare_cached("SELECT count(*) FROM posting WHERE word=?1")?;
    let total: i64 = db.query_row("SELECT coalesce(sum(sections),0)+1 FROM total", [], |r| {
        r.get(0)
    })?;
    let (mut all, mut out) = (0.0, vec![]);
    let mut covered: HashMap<i64, f64> = HashMap::new();
    for ((word, _), term) in words.iter().zip(terms).filter(|(w, _)| !w.1) {
        let mut found: HashSet<i64> = HashSet::new();
        let mut df = 0;
        for (id, _) in term.matches.iter().filter(|m| *m.1 >= 0.4) {
            df += used.query_row([id], |r| r.get::<_, i64>(0))?;
            if let Some(file) = hit {
                for section in places.query_map([*id, file], |r| r.get(0))? {
                    found.insert(section?);
                }
            }
        }
        let weight = (1.0 + total as f64 / (df as f64 + 5.0)).ln();
        all += weight;
        if found.is_empty() {
            out.push((weight, word.clone()));
        }
        for section in found {
            *covered.entry(section).or_default() += weight;
        }
    }
    let most = covered.values().copied().fold(0.0, f64::max);
    out.sort_by(|a, b| b.0.total_cmp(&a.0));
    let share = if all > 0.0 { most / all } else { 1.0 };
    Ok((share, out.into_iter().map(|x| x.1).collect()))
}

pub struct Found {
    pub hits: Vec<Hit>,
    /// Not empty if the best hit is probably not what was meant: the words it does not have.
    pub missing: Vec<String>,
}

/// Best first; equal ones by name, so that the same question always gets the same answer.
fn by_score(a: &(Hit, i64), b: &(Hit, i64)) -> std::cmp::Ordering {
    b.0.score
        .total_cmp(&a.0.score)
        .then_with(|| a.0.path.cmp(&b.0.path))
}

pub fn ask(
    config: &Config,
    db: &Connection,
    question: &str,
    docs: bool,
    limit: usize,
    learned: &Learned,
) -> Result<Found> {
    let rank = if docs { &DOCS } else { &CODE };
    let words = question_words(question);
    let terms = question_terms(rank, config, db, &words, learned)?;
    let hidden = superseded(db)?;
    let defined = if docs {
        HashMap::new()
    } else {
        definitions(db, question, &words)?
    };

    let mut candidates: HashMap<String, Candidate> = HashMap::new();
    let mut section = db.prepare_cached(
        "SELECT f.path,f.main_path,f.in_worktree,f.factor*s.weight,f.mtime,f.id,s.line,s.name,s.kind,s.summary
         FROM section s JOIN file f ON f.id=s.file WHERE s.id=?1",
    )?;
    for (id, score) in score_sections(rank, db, &terms, docs)? {
        let (hit, main_path, in_worktree, file) = section.query_row([id], |r| {
            let path: String = r.get(0)?;
            let score = score * r.get::<_, f64>(3)? * config.weight_of(&path);
            let hit = Hit {
                path,
                line: r.get(6)?,
                name: r.get(7)?,
                kind: r.get(8)?,
                summary: r.get(9)?,
                mtime: r.get(4)?,
                score,
                walks: 0,
            };
            Ok((hit, r.get::<_, String>(1)?, r.get::<_, bool>(2)?, r.get(5)?))
        })?;
        if !in_worktree && hidden.contains(&main_path) {
            continue;
        }
        // Several sections of a document can be answers; a code file answers once.
        let key = if docs {
            format!("{}:{}", hit.path, hit.line)
        } else {
            hit.path.clone()
        };
        let c = candidates.entry(key).or_insert_with(|| Candidate {
            file,
            code: vec![],
            commits: vec![],
        });
        if hit.kind == parse::COMMIT {
            &mut c.commits
        } else {
            &mut c.code
        }
        .push(hit);
    }
    let mut hits: Vec<(Hit, i64)> = candidates
        .into_values()
        .map(|c| (c.file, c))
        .map(|(file, c)| (c.combine(rank), file))
        .collect();

    let best = hits.iter().map(|h| h.0.score).fold(1.0, f64::max);
    // The hit of a file; a file nothing was found in starts at zero. `None`: a newer copy hides it.
    let place = |hits: &mut Vec<(Hit, i64)>, file: i64| -> Result<Option<usize>> {
        let found = hits
            .iter()
            .enumerate()
            .filter(|(_, h)| h.1 == file)
            .max_by(|a, b| a.1.0.score.total_cmp(&b.1.0.score));
        Ok(Some(match found {
            Some((i, _)) => i,
            None => {
                let (path, main_path, in_worktree, mtime): (String, String, bool, i64) = db
                    .query_row(
                        "SELECT path,main_path,in_worktree,mtime FROM file WHERE id=?1",
                        [file],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )?;
                if !in_worktree && hidden.contains(&main_path) {
                    return Ok(None);
                }
                hits.push((
                    Hit {
                        path,
                        line: 1,
                        name: String::new(),
                        kind: String::new(),
                        summary: String::new(),
                        mtime,
                        score: 0.0,
                        walks: 0,
                    },
                    file,
                ));
                hits.len() - 1
            }
        }))
    };
    // Files that define a name written in the question.
    let named: HashSet<i64> = defined
        .iter()
        .filter(|(_, d)| d.bonus >= 1.0)
        .map(|(file, _)| *file)
        .collect();
    for (file, d) in defined {
        let Some(i) = place(&mut hits, file)? else {
            continue;
        };
        let hit = &mut hits[i].0;
        // Keep the file's own relevance so that several definitions stay in a sensible order.
        hit.score += best * d.bonus * config.weight_of(&hit.path);
        if hit.name != d.name && !hit.name.ends_with(&format!("::{}", d.name)) {
            hit.summary.clear();
        }
        (hit.line, hit.name, hit.kind) = (d.line, d.name, d.kind);
    }
    // Paths are only habits, and habits can be wrong: what the words alone answer in full stays first.
    let mut kept: Option<(String, i64)> = None;
    let mut most = PATH_BONUS;
    if !learned.paths.is_empty()
        && let Some((hit, file)) = hits.iter().max_by(|a, b| by_score(b, a))
    {
        let share = if named.contains(file) {
            1.0
        } else {
            fit(db, &words, &terms, Some(*file))?.0
        };
        if share >= FITS {
            kept = Some((hit.path.clone(), hit.line));
        }
        if share >= WEAK {
            most = HABIT;
        }
    }
    for (path, trodden) in &learned.paths {
        let files: Vec<(i64, bool)> = db
            .prepare_cached("SELECT id,id>=?2 FROM file WHERE main_path=?1")?
            .query_map(params![path, DOC_ID], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (file, _) in files.into_iter().filter(|f| f.1 == docs) {
            if let Some(i) = place(&mut hits, file)? {
                hits[i].0.score += best * (PATH_BONUS * trodden.strength).min(most);
                hits[i].0.walks = trodden.walks;
            }
        }
    }
    hits.sort_by(by_score);
    if let Some((path, line)) = kept
        && let Some(i) = hits
            .iter()
            .position(|h| h.0.path == path && h.0.line == line)
    {
        hits[..=i].rotate_right(1);
    }

    let first = hits.first().map(|h| h.1);
    // Where an earlier question like this one led is an answer, whatever its words are.
    let missing = if learned.paths.values().any(|p| p.strength > 0.3) {
        vec![]
    } else {
        match fit(db, &words, &terms, first)? {
            (share, _) if share >= WEAK => vec![],
            (_, missing) => missing,
        }
    };
    let stems: HashSet<&str> = terms
        .iter()
        .flat_map(|t| t.stems.iter().map(String::as_str))
        .collect();
    let mut per_file: HashMap<String, usize> = HashMap::new();
    let mut out = vec![];
    for (mut hit, _) in hits {
        let n = per_file.entry(hit.path.clone()).or_default();
        *n += 1;
        if *n > 2 {
            continue;
        }
        if docs {
            hit.summary = best_line(&hit.summary, &stems);
        }
        out.push(hit);
        if out.len() >= limit {
            break;
        }
    }
    Ok(Found { hits: out, missing })
}

/// The line that contains most of the question.
fn best_line(body: &str, stems: &HashSet<&str>) -> String {
    let mut best = (0, "");
    for line in body.lines() {
        let mut seen: HashSet<&str> = HashSet::new();
        text::words(line, |word, _| {
            seen.extend(stems.iter().copied().find(|s| word.starts_with(s)))
        });
        if seen.len() > best.0 || best.1.is_empty() {
            best = (seen.len(), line);
        }
    }
    best.1.to_string()
}

pub struct Use {
    pub path: String,
    pub lines: String,
    pub definition: Option<(i64, String)>,
}

/// Where a name appears. This matches names, not meaning: something else with the same name is listed too.
pub fn uses(config: &Config, db: &Connection, name: &str) -> Result<Vec<Use>> {
    let hidden = superseded(db)?;
    let mut q = db.prepare(
        "SELECT f.path,m.lines,f.main_path,f.in_worktree,(SELECT min(line)||'|'||kind FROM symbol WHERE file=f.id AND name=?1 AND kind<>'file')
         FROM name n JOIN mention m ON m.name=n.id JOIN file f ON f.id=m.file WHERE n.name=?1",
    )?;
    let rows = q.query_map([name], |r| {
        let definition = r.get::<_, Option<String>>(4)?.and_then(|d| {
            d.split_once('|')
                .map(|(l, k)| (l.parse().unwrap_or(0), k.to_string()))
        });
        Ok((
            Use {
                path: r.get(0)?,
                lines: r.get(1)?,
                definition,
            },
            r.get::<_, String>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })?;
    let mut out = vec![];
    for row in rows {
        let (u, main_path, in_worktree) = row?;
        if in_worktree || !hidden.contains(&main_path) {
            out.push(u);
        }
    }
    out.sort_by(|a, b| {
        let by_weight = config
            .weight_of(&b.path)
            .total_cmp(&config.weight_of(&a.path));
        b.definition
            .is_some()
            .cmp(&a.definition.is_some())
            .then(by_weight)
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(out)
}
