//! Plain text search over exactly the files the index knows: the newest version of each, no build output, no
//! outdated copies. Every line says which function it is in.
use crate::answer::Args;
use crate::config::Config;
use crate::{search, show};
use anyhow::Result;
use rayon::prelude::*;
use regex::Regex;
use rusqlite::Connection;
use std::fmt::Write;

/// Lines shown per file before it is only counted.
const PER_FILE: usize = 6;

struct Found {
    path: String,
    lines: Vec<(usize, String)>,
    total: usize,
}

/// Answers `grep`. Returns the files it found something in.
pub fn grep(
    config: &Config,
    db: &Connection,
    out: &mut String,
    args: &Args,
    max: usize,
) -> Result<Vec<String>> {
    let (pattern, literal) = match Regex::new(&args.subject) {
        Ok(r) => (r, false),
        Err(_) => (Regex::new(&regex::escape(&args.subject))?, true),
    };
    let hidden = search::superseded(db)?;
    let inside = args.inside.replace('\\', "/").to_lowercase();
    let files: Vec<(String, String)> = db
        .prepare_cached("SELECT path,full,main_path,in_worktree FROM file ORDER BY path")?
        .query_map([], |r| {
            Ok((
                (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                r.get::<_, String>(2)?,
                r.get::<_, bool>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|(f, main_path, in_worktree)| {
            let is_doc = f.0.ends_with(".md");
            (*in_worktree || !hidden.contains(main_path))
                && if is_doc { args.docs } else { args.code }
                && f.0.to_lowercase().contains(&inside)
        })
        .map(|(f, ..)| f)
        .collect();
    let mut found: Vec<Found> = files
        .par_iter()
        .filter_map(|(path, full)| {
            let bytes = std::fs::read(full).ok()?;
            let text = String::from_utf8_lossy(&bytes);
            let mut lines = vec![];
            let mut total = 0;
            for (i, line) in text.lines().enumerate() {
                if pattern.is_match(line) {
                    total += 1;
                    if lines.len() < PER_FILE {
                        lines.push((i + 1, line.trim().chars().take(160).collect()));
                    }
                }
            }
            (total > 0).then(|| Found {
                path: path.clone(),
                lines,
                total,
            })
        })
        .collect();
    found.sort_by(|a, b| {
        config
            .weight_of(&b.path)
            .total_cmp(&config.weight_of(&a.path))
            .then_with(|| a.path.cmp(&b.path))
    });
    let total: usize = found.iter().map(|f| f.total).sum();
    writeln!(
        out,
        "{total} lines in {} of {} files{}",
        found.len(),
        files.len(),
        if literal {
            " (not a valid regular expression, searched as plain text)"
        } else {
            ""
        }
    )?;
    let mut left = max;
    for f in &found {
        if left == 0 {
            writeln!(
                out,
                "(shortened, use -n for more or --in to narrow it down)"
            )?;
            break;
        }
        for (line, text) in f.lines.iter().take(left) {
            let name = show::around(db, &f.path, *line)?
                .filter(|p| !p.name.is_empty())
                .map_or(String::new(), |p| format!(" in {}", p.name));
            writeln!(out, "  {}:{line}{name} | {text}", f.path)?;
        }
        let shown = f.lines.len().min(left);
        left -= shown;
        if f.total > shown {
            writeln!(out, "    ({} more in this file)", f.total - shown)?;
        }
    }
    Ok(found.into_iter().take(max).map(|f| f.path).collect())
}
