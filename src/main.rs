use anyhow::{Result, bail};
use dubsar::{
    answer::Args,
    background::{self, Wait},
    config::Config,
    connect, exact, index, journal, mcp, proof, rename, server, session, setup, targets, ui,
    update,
};
use rusqlite::Connection;
use std::io::Write;
use std::path::PathBuf;

const HELP: &str = "dubsar: shared memory for coding agents (code, plans, decisions)

  dubsar init [DIR]                                start here: a config for this directory, and the first index
  dubsar [--config FILE] ask \"question\" [--code | --docs] [-n 5]
  dubsar [--config FILE] ask \"question\" --show       also print the code of the best answer
  dubsar [--config FILE] ask \"question\" --means \"hair=saç, near=yakın\"
                                                   what your words are called here; learned for everybody
  dubsar [--config FILE] learned [word]            what asking has taught so far
  dubsar [--config FILE] forget <word>             unlearn a wrong one
  dubsar [--config FILE] show <name | Type::name | file:line | file:10-40 | file>
                                                   the code itself; for a whole file, its parts
  dubsar [--config FILE] uses <name> [-n 20]       definitions and uses of everything with this name
  dubsar [--config FILE] uses <Type::name>         only that one, exact where analyzed
  dubsar [--config FILE] impact <name | file>      what to check before changing it
  dubsar [--config FILE] grep \"pattern\" [--in part/of/path] [--code | --docs]
                                                   lines that match a regular expression, with their function
  dubsar [--config FILE] run \"git status\" \"tail -n 20 build.log\" [--in DIR] [--full]
                                                   small commands that only look, all at once, without a shell
  dubsar [--config FILE] rename <Type::name> <new> [--in PROJECT] [--apply]
                                                   exact rename; without --apply it only shows what would change
  dubsar [--config FILE] doing \"what\" --file F ...  tell the others; you hear who else is on these files
  dubsar [--config FILE] done                      finished with it
  dubsar [--config FILE] tried \"what failed and why\" --file F ...
  dubsar [--config FILE] notes [word]              what the others are doing and what did not work
  dubsar [--config FILE] record [--label L] -- cargo test
                                                   run a check and remember on which code it passed
  dubsar [--config FILE] proof [word]              what was checked, and whether that still holds
  dubsar [--config FILE] report \"text\" [--commit C]  something seen elsewhere, kept as a report
  dubsar [--config FILE] mcp                       the same as tools for an agent (Model Context Protocol)
  dubsar [--config FILE] connect [claude | claude-desktop | codex]
                                                   make these tools known to a program; without a name, what is connected
  dubsar [--config FILE] disconnect <program>      take that away again
  dubsar [--config FILE] ui                        a window on all of it: the map of files, agents, checks, settings
  dubsar [--config FILE] analyze [name]            run the language analyzer for exact uses (minutes)
  dubsar [--config FILE] refresh                   only bring the index up to date
  dubsar update                                    install the newest release, if there is one
  dubsar [--config FILE] status                    how much is indexed, what is missing

Agents name themselves with --as NAME or the DUBSAR_AGENT variable.
Without --config the DUBSAR_CONFIG variable is used, then dubsar.toml in this directory or any above it.";

fn find_config() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("DUBSAR_CONFIG") {
        return Some(path.into());
    }
    let dir = std::env::current_dir().ok()?;
    dir.ancestors()
        .map(|d| d.join("dubsar.toml"))
        .find(|p| p.is_file())
}

fn analyze(config: &Config, db: &mut Connection, subject: &str, wait: Wait) -> Result<()> {
    let targets = targets::all(config);
    // A full name means that one; anything else is a part of the name of main projects.
    let chosen: Vec<_> = targets
        .iter()
        .filter(|t| t.name == subject || t.main.is_none() && t.name.contains(subject))
        .collect();
    if chosen.is_empty() {
        bail!("nothing to analyze: add [[analyze]] to the config or check the name");
    }
    let Some(_lock) = background::lock(config, wait)? else {
        return Ok(());
    };
    for name in exact::names(db)?
        .iter()
        .filter(|n| targets.iter().all(|t| t.name != **n))
    {
        exact::forget(db, name)?;
    }
    for t in chosen {
        let started = std::time::Instant::now();
        let result = exact::analyze(config, db, t);
        background::note_run(db, &t.name, started.elapsed().as_secs())?;
        let done = result?;
        writeln!(
            std::io::stdout(),
            "{}: {} files, {} symbols, {} s",
            done.name,
            done.files,
            done.symbols,
            done.seconds
        )?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut list = std::env::args().skip(1);
    let (mut path, mut command, mut words, mut in_background) = (None, None, vec![], false);
    let (mut apply, mut no_window) = (false, false);
    let mut args = Args {
        command: String::new(),
        subject: String::new(),
        limit: None,
        code: true,
        docs: true,
        show: false,
        full: false,
        means: String::new(),
        inside: String::new(),
        agent: std::env::var("DUBSAR_AGENT").unwrap_or_default(),
        files: vec![],
        hours: None,
        commit: String::new(),
        dir: std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    let (mut label, mut to_run) = (String::new(), vec![]);
    while let Some(a) = list.next() {
        match a.as_str() {
            "--config" => path = list.next().map(PathBuf::from),
            "--code" => args.docs = false,
            "--docs" => args.code = false,
            "--show" => args.show = true,
            "--full" => args.full = true,
            "--apply" => apply = true,
            "--no-window" => no_window = true,
            "--means" => args.means = list.next().unwrap_or_default(),
            "--in" => args.inside = list.next().unwrap_or_default(),
            "--background" => in_background = true,
            "--as" => args.agent = list.next().unwrap_or_default(),
            "--file" => args.files.extend(list.next()),
            "--hours" => args.hours = list.next().and_then(|x| x.parse().ok()),
            "--commit" => args.commit = list.next().unwrap_or_default(),
            "--label" => label = list.next().unwrap_or_default(),
            "--" => to_run = list.by_ref().collect(),
            "-n" => args.limit = list.next().and_then(|x| x.parse::<usize>().ok()),
            "-V" | "--version" => {
                println!("dubsar {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            _ if command.is_none() => command = Some(a),
            _ => words.push(a),
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        use dubsar::app;
        let shown = match (command.as_deref(), &path) {
            (None, None) if app::was_clicked() => Some(app::start(false)),
            (Some("ui-choose"), _) => Some(app::start(true)),
            (Some("ui-window"), Some(p)) => Some(app::show(p)),
            _ => None,
        };
        if let Some(result) = shown {
            if let Err(e) = result {
                app::complain(&e);
            }
            return Ok(());
        }
    }
    let Some(command) = command else {
        println!("{HELP}");
        return Ok(());
    };
    args.command = command;
    // For `run` every argument is a command of its own.
    args.subject = words.join(if args.command == "run" { "\n" } else { " " });
    if args.command == "update" {
        match update::update()? {
            Some(v) => {
                println!("version {v} is installed; programs that use dubsar have to be restarted")
            }
            None => println!("{} is the newest version", env!("CARGO_PKG_VERSION")),
        }
        return Ok(());
    }
    if args.command == "init" {
        let dir = if args.subject.is_empty() {
            "."
        } else {
            &args.subject
        };
        let file = setup::init(dir.as_ref())?;
        let config = Config::load(&file)?;
        index::refresh(&config, &mut index::open(&config.database)?)?;
        println!(
            "{} is ready\n\n  dubsar ui               the window\n  dubsar connect claude   or codex, or claude-desktop: let your agent use it",
            file.display()
        );
        return Ok(());
    }
    match args.command.as_str() {
        "ask" | "uses" | "show" | "impact" | "grep" | "doing" | "tried" | "report" | "forget"
        | "run"
            if !args.subject.is_empty() => {}
        "mcp" | "serve" | "ui" | "ui-serve" => {}
        "disconnect" if !words.is_empty() => {}
        "rename" if words.len() == 2 => {}
        "record" if !to_run.is_empty() => {}
        "analyze" | "refresh" | "status" | "done" | "notes" | "proof" | "learned" | "connect" => {}
        _ => bail!("unknown command\n\n{HELP}"),
    }
    let Some(path) = path.or_else(find_config) else {
        bail!("no config: pass --config or create dubsar.toml")
    };
    let config = Config::load(&path)?;
    match args.command.as_str() {
        "mcp" => return mcp::run(&config, &path),
        "serve" => return server::serve(config, &path),
        "ui" => return ui::open(&config, &path, !no_window),
        "ui-serve" => return ui::serve(config, &path),
        _ => {}
    }
    if matches!(args.command.as_str(), "connect" | "disconnect") {
        if !args.subject.is_empty() {
            connect::set(&path, &args.subject, args.command == "connect")?;
        }
        let mut out = std::io::stdout();
        for p in connect::state(&path)?["programs"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let text = |k: &str| p[k].as_str().unwrap_or("").to_string();
            let state = match (text("state").as_str(), p["installed"].as_bool()) {
                ("on", _) => "connected".to_string(),
                ("other", _) => format!("connected to something else: {}", text("note")),
                ("broken", _) => text("note"),
                (_, Some(true)) => "not connected".to_string(),
                _ => "not installed".to_string(),
            };
            writeln!(out, "{:<15} {state}", text("id"))?;
        }
        return Ok(());
    }
    if args.command == "record" {
        let journal = journal::open(&config)?;
        let new = proof::New {
            agent: &args.agent,
            label: &label,
            dir: args.dir.as_ref(),
        };
        std::process::exit(proof::record(&journal, &new, &to_run)?);
    }
    if args.command == "analyze" {
        let mut db = index::open(&config.database)?;
        index::refresh(&config, &mut db)?;
        let wait = if in_background {
            Wait::Briefly
        } else {
            Wait::Always
        };
        return analyze(&config, &mut db, &args.subject, wait);
    }
    if args.command == "rename" {
        let mut db = index::open(&config.database)?;
        index::refresh(&config, &mut db)?;
        let _lock = background::lock(&config, Wait::Always)?;
        let text = rename::rename(
            &config,
            &db,
            &rename::Request {
                what: &words[0],
                new: &words[1],
                project: &args.inside,
                dir: &args.dir,
                apply,
                max: args.limit.unwrap_or(40),
            },
        )?;
        std::io::stdout().write_all(text.as_bytes())?;
        return Ok(());
    }
    let text = session::ask(&config, &path, &args)?;
    std::io::stdout().write_all(text.as_bytes())?;
    Ok(())
}
