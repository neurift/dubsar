//! One way to ask, whoever answers: the running server if there is one, this process otherwise.
//! The server is only ever a faster path. Without it, or if it dies half way, the answer is the same.
use crate::answer::{self, Args};
use crate::config::Config;
use crate::{background, index, journal, myelin, reflex, server, usage};
use anyhow::Result;
use std::path::Path;
use std::time::Instant;

/// Answers in this process.
pub fn ask_here(config: &Config, config_path: &Path, args: &Args) -> Result<String> {
    let started = Instant::now();
    let mut journal = journal::open(config)?;
    let mut db = index::open(&config.database)?;
    let report = index::refresh(config, &mut db)?;
    let answer::Answer { mut text, files } =
        answer::answer(config, &db, &mut journal, args, &report)?;
    if answer::is_question(&args.command) {
        // Counting is not worth failing for.
        let _ = usage::open(config).and_then(|u| {
            myelin::walk(&u, &journal, &db, args, &files)?;
            usage::note(&u, &db, args, &text, &files, started.elapsed())
        });
    }
    if let Err(e) = background::start_if_due(config, config_path, &db) {
        text.push_str(&format!(
            "WARNING background analysis did not start: {e:#}\n"
        ));
    }
    Ok(text)
}

/// Answers through the server where the config asks for one, and starts it for the next time if it is not running.
pub fn ask(config: &Config, config_path: &Path, args: &Args) -> Result<String> {
    if args.command == "run" {
        return reflex::run(config, args); // needs no index
    }
    if config.server && answer::is_question(&args.command) {
        match server::ask(config, args) {
            server::Reached::Answer(text) => return Ok(text),
            server::Reached::Nobody => server::start(config, config_path),
            server::Reached::Failed => {}
        }
    }
    ask_here(config, config_path, args)
}
