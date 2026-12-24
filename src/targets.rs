//! What can be analyzed: the configured projects, and the same projects inside active worktrees.
use crate::branches;
use crate::config::{Analyze, Config};
use std::path::PathBuf;

pub struct Target<'a> {
    /// Prefix of its files in answers, e.g. `wt/feature/server`.
    pub name: String,
    pub path: PathBuf,
    pub settings: &'a Analyze,
    /// For a worktree: the project in the main tree. Files that are the same there are indexed under that name.
    pub main: Option<(String, PathBuf)>,
}

pub fn all(config: &Config) -> Vec<Target<'_>> {
    let mut out = vec![];
    for settings in &config.analyze {
        out.push(Target {
            name: settings.name.clone(),
            path: settings.path.clone(),
            settings,
            main: None,
        });
        for repo in &config.repo {
            let Ok(inside) = settings.path.strip_prefix(&repo.path) else {
                continue;
            };
            for tree in branches::active(repo).1 {
                let path = tree.path.join(inside);
                if path.is_dir() {
                    let inside = inside.to_string_lossy().replace('\\', "/");
                    let name = format!("{}/{inside}", branches::shown_name(repo, &tree))
                        .trim_end_matches('/')
                        .to_string();
                    out.push(Target {
                        name,
                        path,
                        settings,
                        main: Some((settings.name.clone(), settings.path.clone())),
                    });
                }
            }
        }
    }
    out
}
