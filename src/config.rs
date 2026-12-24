//! Project configuration (TOML). Nothing project-specific lives in the code.
use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub database: PathBuf,
    /// Notes and test results; next to the index if not given. Unlike the index it cannot be rebuilt.
    pub journal: Option<PathBuf>,
    /// Keep a process running that answers faster. It starts with the first question and ends when unused.
    #[serde(default)]
    pub server: bool,
    /// Look for a new version once a day and install it.
    #[serde(default)]
    pub auto_update: bool,
    #[serde(default)]
    pub root: Vec<Root>,
    #[serde(default)]
    pub repo: Vec<Repo>,
    #[serde(default)]
    pub analyze: Vec<Analyze>,
    /// First matching pattern wins.
    #[serde(default)]
    pub weight: Vec<Weight>,
    /// Word in a question -> space separated words that may stand for it in the code.
    #[serde(default)]
    pub synonyms: HashMap<String, String>,
    /// Exact names, or prefixes when they end with `*`. Dot directories are always skipped.
    #[serde(default)]
    pub skip_dirs: Vec<String>,
    #[serde(default)]
    pub skip_files: Vec<String>,
    #[serde(default)]
    pub reflex: Reflex,
}

/// What `run` may look at, besides the directories above.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Reflex {
    #[serde(default)]
    pub dirs: Vec<PathBuf>,
    /// Names it never opens, `*` stands for anything. Keys, tokens and `.env` files are always private.
    #[serde(default)]
    pub private: Vec<String>,
}

/// A directory (or a single file) to index.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Root {
    pub path: PathBuf,
    /// Prefix shown in answers.
    pub name: String,
    #[serde(default = "code_extensions")]
    pub ext: Vec<String>,
    #[serde(default = "default_depth")]
    pub depth: usize,
    /// Documents this file does not link to rank lower.
    pub index: Option<String>,
}

/// The main tree of a git repository. Files that differ in recently committed worktrees are added automatically.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    pub path: PathBuf,
    pub name: String,
    /// How a worktree is shown in answers; `{}` becomes its directory name.
    pub worktree_name: String,
    pub dirs: Vec<String>,
    #[serde(default = "default_worktree_hours")]
    pub worktree_hours: u64,
}

/// A project a language analyzer can describe exactly.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Analyze {
    pub path: PathBuf,
    /// The name this directory has in answers, e.g. `game/server`.
    pub name: String,
    /// Any program that writes SCIP; `{path}` and `{out}` are filled in.
    #[serde(default = "rust_analyzer")]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Analyze again in the background when files have changed, at most this often. Without it, only on request.
    pub auto_minutes: Option<u64>,
}

fn rust_analyzer() -> Vec<String> {
    // Vendored libraries can be many times larger than the project itself; their files are not indexed anyway.
    [
        "rust-analyzer",
        "scip",
        "{path}",
        "--output",
        "{out}",
        "--exclude-vendored-libraries",
    ]
    .map(String::from)
    .to_vec()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weight {
    pub pattern: String,
    pub factor: f64,
    #[serde(skip)]
    regex: Option<Regex>,
}

pub fn code_extensions() -> Vec<String> {
    [
        "rs", "py", "hlsl", "hlsli", "ps1", "sh", "js", "mjs", "ts", "c", "h", "cpp", "hpp", "cs",
    ]
    .map(String::from)
    .to_vec()
}

fn default_depth() -> usize {
    64
}

fn default_worktree_hours() -> u64 {
    6
}

fn matches_any(patterns: &[String], name: &str) -> bool {
    patterns.iter().any(|p| {
        p.strip_suffix('*')
            .map_or(name == p, |prefix| name.starts_with(prefix))
    })
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let mut config: Config =
            toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))?;
        for w in &mut config.weight {
            w.regex = Some(
                Regex::new(&w.pattern).with_context(|| format!("invalid pattern {}", w.pattern))?,
            );
        }
        for repo in &config.repo {
            for dir in &repo.dirs {
                config.root.push(Root {
                    path: repo.path.join(dir),
                    name: format!("{}/{dir}", repo.name),
                    ext: code_extensions(),
                    depth: default_depth(),
                    index: None,
                });
            }
        }
        Ok(config)
    }

    pub fn weight_of(&self, path: &str) -> f64 {
        self.weight
            .iter()
            .find(|w| w.regex.as_ref().is_some_and(|r| r.is_match(path)))
            .map_or(1.0, |w| w.factor)
    }

    pub fn skips_dir(&self, name: &str) -> bool {
        name.starts_with('.') || matches_any(&self.skip_dirs, name)
    }

    pub fn skips_file(&self, name: &str) -> bool {
        matches_any(&self.skip_files, name)
    }
}
