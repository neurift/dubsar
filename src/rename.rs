//! Renames one thing everywhere it is meant, and nothing else that happens to have the same name.
//!
//! The analyzer runs for every rename, so the places are those of the files as they are now. Everything is worked
//! out before the first file is written; if a single place is not what it should be, no file is touched.
use crate::config::Config;
use crate::exact;
use crate::exact::{Fields, Value, readable, run_analyzer};
use crate::targets::{self, Target};
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use tree_sitter::{Node, Parser};

/// One occurrence: byte range in a file, and whether this is the definition.
struct Spot {
    file: usize,
    start: usize,
    end: usize,
    defines: bool,
}

struct Analysis {
    /// (path inside the project, content)
    files: Vec<(String, String)>,
    /// symbol as the analyzer writes it -> where
    symbols: HashMap<String, Vec<Spot>>,
}

/// Byte position of a character column; columns count bytes, or UTF-16 units if the analyzer says so.
fn byte_at(line: &str, column: usize, utf16: bool) -> Option<usize> {
    if !utf16 {
        return line.is_char_boundary(column).then_some(column);
    }
    let mut units = 0;
    for (at, c) in line.char_indices() {
        if units == column {
            return Some(at);
        }
        units += c.len_utf16();
    }
    (units == column).then_some(line.len())
}

fn read(bytes: &[u8], root: &Path) -> Result<Analysis> {
    let mut out = Analysis {
        files: vec![],
        symbols: HashMap::new(),
    };
    for (field, value) in Fields(bytes) {
        let (2, Value::Bytes(document)) = (field, value) else {
            continue;
        };
        let (mut path, mut utf16) = (None, false);
        for (field, value) in Fields(document) {
            match (field, value) {
                (1, Value::Bytes(b)) => path = std::str::from_utf8(b).ok(),
                (6, Value::Number(n)) => utf16 = n == 2,
                _ => {}
            }
        }
        let Some(path) = path.map(|p| p.replace('\\', "/")) else {
            continue;
        };
        // Only text that can be written back unchanged.
        let Ok(content) = std::fs::read_to_string(root.join(&path)) else {
            continue;
        };
        let starts: Vec<usize> = std::iter::once(0)
            .chain(content.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        let file = out.files.len();
        for (field, value) in Fields(document) {
            let (2, Value::Bytes(occurrence)) = (field, value) else {
                continue;
            };
            let (mut range, mut symbol, mut roles) = (vec![], "", 0);
            for (field, value) in Fields(occurrence) {
                match (field, value) {
                    (1, Value::Bytes(b)) => {
                        let mut numbers = Fields(b);
                        while let Some(n) = numbers.varint() {
                            range.push(n as usize);
                        }
                    }
                    (2, Value::Bytes(s)) => symbol = std::str::from_utf8(s).unwrap_or(""),
                    (3, Value::Number(r)) => roles = r,
                    _ => {}
                }
            }
            let (line, from, to_line, to) = match range[..] {
                [line, from, to] => (line, from, line, to),
                [line, from, to_line, to] => (line, from, to_line, to),
                _ => continue,
            };
            let at = |line: usize, column: usize| {
                let start = *starts.get(line)?;
                let end = starts.get(line + 1).copied().unwrap_or(content.len());
                Some(start + byte_at(&content[start..end], column, utf16)?)
            };
            let (Some(start), Some(end)) = (at(line, from), at(to_line, to)) else {
                bail!("{path} changed while it was analyzed; try again");
            };
            out.symbols
                .entry(symbol.to_string())
                .or_default()
                .push(Spot {
                    file,
                    start,
                    end,
                    defines: roles & 1 == 1,
                });
        }
        out.files.push((path, content));
    }
    Ok(out)
}

/// `...impl#[Type][Trait]name().` -> Trait
fn implements(symbol: &str) -> Option<String> {
    let tail = &symbol[symbol.rfind("impl#[")? + "impl#[".len()..];
    let second = tail.split("][").nth(1)?;
    let name = second.trim_matches('`').split(['<', ']', '`']).next()?;
    let name = name.rsplit("::").next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
}

const KEYWORDS: &[&str] = &[
    "_", "as", "async", "await", "break", "class", "const", "continue", "crate", "def", "dyn",
    "else", "enum", "extern", "false", "fn", "for", "from", "gen", "if", "impl", "import", "in",
    "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static",
    "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while", "yield",
];

fn syntax_tree(path: &str, content: &str) -> Option<tree_sitter::Tree> {
    let language = match path.rsplit_once('.')?.1 {
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "py" => tree_sitter_python::LANGUAGE.into(),
        _ => return None,
    };
    let mut parser = Parser::new();
    parser.set_language(&language).ok()?;
    parser.parse(content, None)
}

/// `Point { x }` means `Point { x: x }`: only the field is renamed, the variable next to it stays.
fn shorthand(tree: &tree_sitter::Tree, start: usize, end: usize) -> Option<usize> {
    let mut node: Node = tree.root_node().descendant_for_byte_range(start, end)?;
    loop {
        match node.kind() {
            "shorthand_field_initializer" => return Some(node.start_byte()),
            "field_pattern" => {
                return node
                    .child_by_field_name("pattern")
                    .is_none()
                    .then(|| node.start_byte());
            }
            "identifier" | "shorthand_field_identifier" | "field_identifier" => {
                node = node.parent()?;
            }
            _ => return None,
        }
    }
}

/// In a comment, in a string, or in code?
fn place_kind(tree: Option<&tree_sitter::Tree>, at: usize) -> &'static str {
    let mut node = tree.and_then(|t| t.root_node().descendant_for_byte_range(at, at + 1));
    while let Some(n) = node {
        if n.kind().contains("comment") {
            return "comment";
        }
        if n.kind().contains("string") {
            return "string";
        }
        node = n.parent();
    }
    "code"
}

struct Plan {
    /// file -> (byte range, new text), in order
    edits: BTreeMap<usize, BTreeMap<(usize, usize), String>>,
    /// Same word elsewhere in the project that nothing explains: (path, line, comment / string / code, text)
    unsure: Vec<(String, usize, &'static str, String)>,
    name: String,
    also: usize,
}

fn plan(a: &Analysis, what: &str, new: &str) -> Result<Plan> {
    let old = what.rsplit("::").next().unwrap_or(what);
    let matches = |full: &str| full == what || full.ends_with(&format!("::{what}"));
    let defined: Vec<(&String, String, &str)> = a
        .symbols
        .iter()
        .filter(|(_, spots)| spots.iter().any(|s| s.defines))
        .filter_map(|(s, _)| {
            let (name, full, kind) = readable(s)?;
            (name == old && matches(&full)).then_some((s, full, kind))
        })
        .collect();
    let (symbol, full, kind) = match &defined[..] {
        [] => bail!(
            "nothing called {what} is defined in this project (locals and parameters are not supported)"
        ),
        [one] => one,
        many => {
            let mut names: Vec<&str> = many.iter().map(|d| d.1.as_str()).collect();
            names.sort_unstable();
            bail!(
                "{} things are called {what}; name one of them:\n  {}",
                many.len(),
                names.join("\n  ")
            )
        }
    };
    if *kind == "module" {
        bail!("{full} is a module; its file would have to move too, which rename does not do");
    }
    if let Some(t) = implements(symbol) {
        bail!("{full} implements the trait {t}; rename {t}::{old}, its implementations follow");
    }
    let scope = full.rsplit_once("::").map_or("", |x| x.0);
    for (s, spots) in &a.symbols {
        let taken = spots.iter().any(|x| x.defines)
            && readable(s).is_some_and(|(_, other, _)| other == format!("{scope}::{new}"));
        if taken {
            bail!("{scope}::{new} exists already");
        }
    }
    // A trait's method and its implementations are one name.
    let mut chosen: Vec<&String> = vec![symbol];
    let owner = scope.rsplit("::").next().unwrap_or("");
    let implementations: Vec<&String> = a
        .symbols
        .keys()
        .filter(|s| {
            implements(s).as_deref() == Some(owner)
                && readable(s).is_some_and(|(name, ..)| name == old)
        })
        .collect();
    if !implementations.is_empty() {
        let same_name = a
            .symbols
            .iter()
            .filter(|(_, spots)| spots.iter().any(|x| x.defines))
            .filter_map(|(s, _)| readable(s))
            .filter(|(name, _, kind)| name == owner && *kind == "type")
            .count();
        if same_name > 1 {
            bail!(
                "there are {same_name} things called {owner}, so it is not certain which implementations belong to {full}"
            );
        }
        chosen.extend(&implementations);
    }

    let trees: Vec<Option<tree_sitter::Tree>> =
        a.files.iter().map(|(p, c)| syntax_tree(p, c)).collect();
    let mut edits: BTreeMap<usize, BTreeMap<(usize, usize), String>> = BTreeMap::new();
    for spot in chosen.iter().flat_map(|s| &a.symbols[*s]) {
        let (path, content) = &a.files[spot.file];
        let found = &content[spot.start..spot.end];
        let line = || content[..spot.start].matches('\n').count() + 1;
        let word = found.strip_prefix("r#").unwrap_or(found);
        if word != old {
            // `Self`, or the name it was imported as
            let alias = is_identifier(word)
                && (word == "Self" || content.contains(&format!("{old} as {word}")));
            if alias {
                continue;
            }
            bail!(
                "{path}:{} refers to {full} but says `{}`; nothing was changed",
                line(),
                found.chars().take(40).collect::<String>()
            );
        }
        let (range, text) = match trees[spot.file]
            .as_ref()
            .and_then(|t| shorthand(t, spot.start, spot.end))
        {
            Some(from) => (
                (from, spot.end),
                format!("{new}: {}", &content[from..spot.end]),
            ),
            None => ((spot.start, spot.end), new.to_string()),
        };
        edits.entry(spot.file).or_default().insert(range, text);
    }

    // The same word where the analyzer sees nothing: comments, strings, code switched off in this build.
    let explained: HashSet<(usize, usize)> = a
        .symbols
        .values()
        .flatten()
        .map(|s| (s.file, s.start))
        .collect();
    let mut unsure = vec![];
    for (i, (path, content)) in a.files.iter().enumerate() {
        for (at, _) in content.match_indices(old) {
            let outside = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '_');
            let raw = at
                .checked_sub(2)
                .filter(|s| content.get(*s..at) == Some("r#"));
            if !outside(content[..at].chars().next_back())
                || !outside(content[at + old.len()..].chars().next())
                || explained.contains(&(i, at))
                || raw.is_some_and(|s| explained.contains(&(i, s)))
            {
                continue;
            }
            let start = content[..at].rfind('\n').map_or(0, |x| x + 1);
            let line = content[start..].lines().next().unwrap_or("").trim();
            unsure.push((
                path.clone(),
                content[..at].matches('\n').count() + 1,
                place_kind(trees[i].as_ref(), at),
                line.chars().take(110).collect(),
            ));
        }
    }
    unsure.sort_by_key(|u| u.2 != "code");
    Ok(Plan {
        edits,
        unsure,
        name: full.clone(),
        also: implementations.len(),
    })
}

/// All files or none.
fn write_all(root: &Path, new: &[(PathBuf, String, String)]) -> Result<()> {
    for (path, old, _) in new {
        if std::fs::read_to_string(root.join(path)).ok().as_ref() != Some(old) {
            bail!("{} changed meanwhile; nothing was changed", path.display());
        }
    }
    for (i, (path, _, text)) in new.iter().enumerate() {
        if let Err(e) = std::fs::write(root.join(path), text) {
            for (path, old, _) in &new[..=i] {
                let _ = std::fs::write(root.join(path), old);
            }
            bail!(
                "cannot write {}: {e}; the others were put back",
                path.display()
            );
        }
    }
    Ok(())
}

/// The project to work in: the one named, the one around the current directory, or the one that defines the name.
fn choose<'a>(
    config: &'a Config,
    db: &Connection,
    what: &str,
    project: &str,
    dir: &str,
) -> Result<Target<'a>> {
    let mut all = targets::all(config);
    let names = |all: &[Target]| {
        all.iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
            .join("\n  ")
    };
    if !project.is_empty() {
        let list = names(&all);
        let i = all.iter().position(|t| t.name == project);
        return Ok(all.swap_remove(
            i.with_context(|| format!("no project called {project}; there are:\n  {list}"))?,
        ));
    }
    if let Some(i) = all.iter().position(|t| Path::new(dir).starts_with(&t.path)) {
        return Ok(all.swap_remove(i));
    }
    let current = exact::Current::load(db)?;
    let homes: BTreeSet<usize> = exact::find(db, what, &current)?
        .iter()
        .filter_map(|e| e.definition.as_ref())
        .filter_map(|(path, _)| {
            all.iter().position(|t| {
                path.strip_prefix(&t.name)
                    .is_some_and(|r| r.starts_with('/'))
            })
        })
        .collect();
    match homes.iter().collect::<Vec<_>>()[..] {
        [one] => Ok(all.swap_remove(*one)),
        _ => bail!(
            "in which project? pass --in with one of:\n  {}",
            names(&all)
        ),
    }
}

pub struct Request<'a> {
    pub what: &'a str,
    pub new: &'a str,
    pub project: &'a str,
    pub dir: &'a str,
    pub apply: bool,
    pub max: usize,
}

pub fn rename(config: &Config, db: &Connection, r: &Request) -> Result<String> {
    if !is_identifier(r.new) || KEYWORDS.contains(&r.new) {
        bail!("`{}` cannot be a name", r.new);
    }
    let old = r.what.rsplit("::").next().unwrap_or(r.what);
    if old == r.new {
        bail!("that is its name already");
    }
    let target = choose(config, db, r.what, r.project, r.dir)?;
    let out_file = config
        .database
        .with_extension(format!("rename.{}.scip", std::process::id()));
    let ran = run_analyzer(&target, &out_file, true).and_then(|()| {
        std::fs::read(&out_file).with_context(|| "no output from the analyzer".to_string())
    });
    let _ = std::fs::remove_file(&out_file);
    let analysis = read(&ran?, &target.path)?;
    let plan = plan(&analysis, r.what, r.new)?;

    let mut out = String::new();
    let count: usize = plan.edits.values().map(BTreeMap::len).sum();
    writeln!(
        out,
        "{} -> {} in {}: {count} places in {} files{}",
        plan.name,
        r.new,
        target.name,
        plan.edits.len(),
        match plan.also {
            0 => String::new(),
            n => format!(", with {n} implementations"),
        }
    )?;
    let mut changed = vec![];
    let mut left = r.max;
    for (file, edits) in &plan.edits {
        let (path, content) = &analysis.files[*file];
        let mut text = String::with_capacity(content.len());
        let mut done = 0;
        for ((start, end), new) in edits {
            text.push_str(&content[done..*start]);
            text.push_str(new);
            done = *end;
        }
        text.push_str(&content[done..]);
        let mut lines: Vec<usize> = edits
            .keys()
            .map(|(start, _)| content[..*start].matches('\n').count())
            .collect();
        lines.dedup();
        for line in lines.iter().take(left) {
            let new_line = text.lines().nth(*line).unwrap_or("").trim();
            let short: String = new_line.chars().take(120).collect();
            writeln!(out, "  {path}:{} {short}", line + 1)?;
        }
        left = left.saturating_sub(lines.len());
        changed.push((PathBuf::from(path), content.clone(), text));
    }
    if left == 0 {
        writeln!(out, "  (shortened, use -n for more)")?;
    }
    // The same crate can be part of other projects of this tree.
    let prefix = format!("{}/", target.name);
    let main = target.main.as_ref().map(|m| format!("{}/", m.0));
    let current = exact::Current::load(db)?;
    let elsewhere: BTreeSet<String> = exact::find(db, &plan.name, &current)?
        .into_iter()
        .filter(|e| e.full_name == plan.name)
        .flat_map(|e| e.uses)
        .map(|u| u.0)
        .filter(|p| !p.starts_with(&prefix) && !main.as_ref().is_some_and(|m| p.starts_with(m)))
        .collect();
    if !elsewhere.is_empty() {
        writeln!(
            out,
            "WARNING also used outside this project, not renamed there: {}",
            elsewhere.into_iter().take(5).collect::<Vec<_>>().join(", ")
        )?;
    }
    if !plan.unsure.is_empty() {
        writeln!(
            out,
            "NOT CHANGED, the same word where the analyzer sees nothing (comments, strings, macros, code switched off in this build): {}",
            plan.unsure.len()
        )?;
        for (path, line, kind, text) in plan.unsure.iter().take(20) {
            writeln!(out, "  {path}:{line} [{kind}] {text}")?;
        }
    }
    if r.apply {
        write_all(&target.path, &changed)?;
        writeln!(out, "DONE, {} files written; now compile it", changed.len())?;
    } else {
        writeln!(out, "nothing was changed yet; add --apply to do it")?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_parts() {
        assert_eq!(
            implements("rust-analyzer cargo c 0.1.0 a/impl#[Door][Opens]open()."),
            Some("Opens".into())
        );
        assert_eq!(
            implements("rust-analyzer cargo c 0.1.0 a/impl#[`Grid<T>`][`fmt::Display`]fmt()."),
            Some("Display".into())
        );
        assert_eq!(
            implements("rust-analyzer cargo c 0.1.0 a/impl#[Door]open()."),
            None
        );
        assert_eq!(byte_at("aığb", 3, true), Some(5));
        assert_eq!(byte_at("aığb", 2, false), None);
        assert!(is_identifier("köprü_2") && !is_identifier("2x") && !is_identifier("a-b"));
    }
}
