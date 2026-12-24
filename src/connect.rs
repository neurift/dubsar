//! Tells the agents on this computer where dubsar is, so that nobody has to edit their settings by hand.
//!
//! Only one entry called `dubsar` is ever written or removed, always the same command: this program with this config.
//! Claude Code rewrites its settings while it runs, so its own command changes them. The other files are changed in
//! place, everything else in them stays, and the previous version is kept next to them.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const NAME: &str = "dubsar";
const PATIENCE: Duration = Duration::from_secs(40);

#[derive(Clone, Copy, PartialEq)]
enum Program {
    ClaudeCode,
    ClaudeDesktop,
    Codex,
}

const ALL: [Program; 3] = [Program::ClaudeCode, Program::ClaudeDesktop, Program::Codex];

/// How an agent starts dubsar.
struct Entry {
    command: String,
    args: Vec<String>,
}

fn plain(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    text.strip_prefix("//?/").unwrap_or(&text).to_string()
}

fn entry(config_path: &Path) -> Result<Entry> {
    let config = plain(&std::path::absolute(config_path)?);
    Ok(Entry {
        command: plain(&std::env::current_exe()?),
        args: vec!["--config".into(), config, "mcp".into()],
    })
}

fn directory(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn home() -> Result<PathBuf> {
    std::env::home_dir().context("this computer does not say where your home directory is")
}

/// A program by the name one types, wherever PATH or its own installer put it.
fn executable(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> =
        std::env::var_os("PATH").map_or(vec![], |p| std::env::split_paths(&p).collect());
    dirs.extend(home().ok().map(|h| h.join(".local/bin")));
    let endings: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd"]
    } else {
        &[""]
    };
    dirs.iter()
        .flat_map(|d| endings.iter().map(move |e| d.join(format!("{name}{e}"))))
        .find(|p| p.is_file())
}

fn desktop_dir() -> Result<PathBuf> {
    if cfg!(target_os = "macos") {
        return Ok(home()?.join("Library/Application Support/Claude"));
    }
    if !cfg!(windows) {
        let base = directory("XDG_CONFIG_HOME").map_or_else(|| Ok(home()?.join(".config")), Ok);
        return base.map(|b: PathBuf| b.join("Claude"));
    }
    // Installed from the store, it sees a private copy of the usual directory.
    let packages = directory("LOCALAPPDATA").map(|d| d.join("Packages"));
    let private = packages
        .and_then(|p| std::fs::read_dir(p).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("Claude_"))
        .map(|e| e.path().join("LocalCache/Roaming/Claude"))
        .find(|p| p.is_dir());
    match private {
        Some(p) => Ok(p),
        None => Ok(directory("APPDATA").context("no APPDATA")?.join("Claude")),
    }
}

impl Program {
    fn id(self) -> &'static str {
        match self {
            Program::ClaudeCode => "claude",
            Program::ClaudeDesktop => "claude-desktop",
            Program::Codex => "codex",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Program::ClaudeCode => "Claude Code",
            Program::ClaudeDesktop => "Claude Desktop",
            Program::Codex => "Codex (GPT)",
        }
    }

    fn file(self) -> Result<PathBuf> {
        Ok(match self {
            Program::ClaudeCode => directory("CLAUDE_CONFIG_DIR")
                .map_or_else(home, Ok)?
                .join(".claude.json"),
            Program::ClaudeDesktop => desktop_dir()?.join("claude_desktop_config.json"),
            Program::Codex => directory("CODEX_HOME")
                .map_or_else(|| Ok(home()?.join(".codex")), anyhow::Ok)?
                .join("config.toml"),
        })
    }

    fn installed(self) -> bool {
        match self {
            Program::ClaudeCode => executable("claude").is_some(),
            _ => {
                self.file()
                    .is_ok_and(|f| f.parent().is_some_and(Path::is_dir))
                    || self == Program::Codex && executable("codex").is_some()
            }
        }
    }

    /// The entry called dubsar, as it is now.
    fn current(self) -> Result<Option<Entry>> {
        let file = self.file()?;
        let Some(text) = read(&file)? else {
            return Ok(None);
        };
        let found = if self == Program::Codex {
            let all: toml::Table = text.parse().with_context(|| unreadable(&file))?;
            let all = serde_json::to_value(all)?;
            all["mcp_servers"][NAME].clone()
        } else {
            parse_json(&text, &file)?["mcpServers"][NAME].clone()
        };
        if found.is_null() {
            return Ok(None);
        }
        let args = found["args"].as_array().into_iter().flatten();
        Ok(Some(Entry {
            command: found["command"].as_str().unwrap_or("").to_string(),
            args: args.filter_map(Value::as_str).map(String::from).collect(),
        }))
    }
}

fn unreadable(file: &Path) -> String {
    format!("{} cannot be read, so it is left alone", file.display())
}

fn read(file: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(file) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| unreadable(file)),
    }
}

fn parse_json(text: &str, file: &Path) -> Result<Value> {
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(text).with_context(|| unreadable(file))
}

fn same(a: &str, b: &str) -> bool {
    let even = |s: &str| {
        let s = plain(Path::new(s));
        if cfg!(windows) { s.to_lowercase() } else { s }
    };
    even(a) == even(b)
}

fn is_ours(found: &Entry, wanted: &Entry) -> bool {
    same(&found.command, &wanted.command)
        && found.args.len() == wanted.args.len()
        && found.args.iter().zip(&wanted.args).all(|(a, b)| same(a, b))
}

/// What the window and `dubsar connect` show. `state` is `on`, `other` (another program or project), `off` or `broken`.
pub fn state(config_path: &Path) -> Result<Value> {
    let wanted = entry(config_path)?;
    let programs: Vec<Value> = ALL
        .into_iter()
        .map(|p| {
            let (state, note) = match p.current() {
                Ok(None) => ("off", String::new()),
                Ok(Some(e)) if is_ours(&e, &wanted) => ("on", String::new()),
                Ok(Some(e)) => ("other", format!("{} {}", e.command, e.args.join(" "))),
                Err(e) => ("broken", format!("{e:#}")),
            };
            json!({"id": p.id(), "title": p.title(), "installed": p.installed(), "state": state, "note": note,
                   "file": p.file().map(|f| plain(&f)).unwrap_or_default()})
        })
        .collect();
    let by_hand = json!({"mcpServers": {NAME: {"command": wanted.command, "args": wanted.args}}});
    Ok(json!({"programs": programs, "by_hand": serde_json::to_string_pretty(&by_hand)?}))
}

/// Connects a program to this index, or takes the connection away again.
pub fn set(config_path: &Path, id: &str, on: bool) -> Result<()> {
    let Some(program) = ALL.into_iter().find(|p| p.id() == id) else {
        bail!("no program called `{id}`; there are claude, claude-desktop and codex");
    };
    if !program.installed() {
        bail!("{} is not installed on this computer", program.title());
    }
    let wanted = entry(config_path)?;
    let now = program.current()?;
    match (&now, on) {
        (Some(e), true) if is_ours(e, &wanted) => return Ok(()),
        (None, false) => return Ok(()),
        _ => {}
    }
    match program {
        Program::ClaudeCode => {
            if now.is_some() {
                claude(&["mcp", "remove", "--scope", "user", NAME])?;
            }
            if on {
                let mut args = vec!["mcp", "add", "--scope", "user", NAME, "--", &wanted.command];
                args.extend(wanted.args.iter().map(String::as_str));
                if let Err(e) = claude(&args) {
                    if let Some(old) = &now {
                        let mut args =
                            vec!["mcp", "add", "--scope", "user", NAME, "--", &old.command];
                        args.extend(old.args.iter().map(String::as_str));
                        let _ = claude(&args);
                    }
                    return Err(e);
                }
            }
        }
        Program::ClaudeDesktop => {
            let file = program.file()?;
            let old = read(&file)?;
            let mut all = parse_json(old.as_deref().unwrap_or(""), &file)?;
            let servers = all
                .as_object_mut()
                .with_context(|| unreadable(&file))?
                .entry("mcpServers")
                .or_insert(json!({}))
                .as_object_mut()
                .with_context(|| unreadable(&file))?;
            if on {
                servers.insert(
                    NAME.into(),
                    json!({"command": wanted.command, "args": wanted.args}),
                );
            } else {
                servers.shift_remove(NAME);
            }
            replace(&file, old, &(serde_json::to_string_pretty(&all)? + "\n"))?;
        }
        Program::Codex => {
            use toml_edit::{Array, DocumentMut, Item, Table, value};
            let file = program.file()?;
            let old = read(&file)?;
            let mut all: DocumentMut = old
                .as_deref()
                .unwrap_or("")
                .parse()
                .with_context(|| unreadable(&file))?;
            let servers = all
                .entry("mcp_servers")
                .or_insert_with(|| {
                    let mut t = Table::new();
                    t.set_implicit(true);
                    Item::Table(t)
                })
                .as_table_like_mut()
                .with_context(|| unreadable(&file))?;
            if on {
                let mut t = Table::new();
                t["command"] = value(&wanted.command);
                t["args"] = value(Array::from_iter(wanted.args.iter()));
                servers.insert(NAME, Item::Table(t));
            } else {
                servers.remove(NAME);
            }
            replace(&file, old, &all.to_string())?;
        }
    }
    let after = program.current()?;
    if after.is_some_and(|e| is_ours(&e, &wanted)) != on {
        bail!("{} did not keep the change", program.title());
    }
    Ok(())
}

/// The new text takes the place of the old one in one step, and the old one stays next to it.
fn replace(file: &Path, old: Option<String>, new: &str) -> Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A link to a file somewhere else stays a link.
    let file = file.canonicalize().unwrap_or(file.to_path_buf());
    let beside = |ending: &str| {
        let mut name = file.clone().into_os_string();
        name.push(ending);
        PathBuf::from(name)
    };
    if let Some(old) = old {
        std::fs::write(beside(".before-dubsar"), old)?;
    }
    let fresh = beside(".dubsar-new");
    std::fs::write(&fresh, new)?;
    if let Ok(m) = file.metadata() {
        std::fs::set_permissions(&fresh, m.permissions())?;
    }
    std::fs::rename(&fresh, &file)?;
    Ok(())
}

fn claude(args: &[&str]) -> Result<()> {
    let program = executable("claude").context("Claude Code is not installed on this computer")?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(home()?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // no console window
    let mut child = cmd.spawn()?;
    let began = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if began.elapsed() > PATIENCE {
            let _ = child.kill();
            bail!("Claude Code did not answer");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if !status.success() {
        let mut why = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut e, &mut why);
        }
        bail!("Claude Code refused: {}", why.trim());
    }
    Ok(())
}
