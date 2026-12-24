//! Connecting programs: one entry is written, nothing else changes, and it can be taken back.
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn home() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let here = dir.path().to_string_lossy().replace('\\', "/");
    fs::create_dir_all(dir.path().join("a src")).unwrap();
    fs::write(
        dir.path().join("my project.toml"),
        format!("database='{here}/x.db'\n[[root]]\npath='{here}/a src'\nname='src'\n"),
    )
    .unwrap();
    dir
}

/// Runs with a home of its own, so that the settings of whoever runs the tests are never touched.
fn run(home: &Path, words: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_dubsar"))
        .arg("--config")
        .arg(home.join("my project.toml"))
        .args(words)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("roaming"))
        .env("LOCALAPPDATA", home.join("local"))
        .env("XDG_CONFIG_HOME", home.join("roaming"))
        .env("CODEX_HOME", home.join("codex"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("PATH", home.join("bin"))
        .output()
        .unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.success(), text(&out.stdout) + &text(&out.stderr))
}

#[test]
fn codex_keeps_everything_else() {
    let h = home();
    assert!(
        run(h.path(), &["connect"])
            .1
            .contains("codex           not installed")
    );
    let dir = h.path().join("codex");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("config.toml");
    let first = "# mine\nmodel = \"gpt\" # best\n\n[mcp_servers.other]\ncommand = \"x\"\n";
    fs::write(&file, first).unwrap();
    let (ok, text) = run(h.path(), &["connect", "codex"]);
    assert!(ok && text.contains("codex           connected\n"), "{text}");
    let new = fs::read_to_string(&file).unwrap();
    assert!(new.starts_with(first), "{new}");
    let read: toml::Table = new.parse().unwrap();
    let args = read["mcp_servers"]["dubsar"]["args"].as_array().unwrap();
    assert!(args[1].as_str().unwrap().ends_with("/my project.toml"));
    assert_eq!(args[2].as_str(), Some("mcp"));
    // once more changes nothing, taking it back gives the old file
    assert!(run(h.path(), &["connect", "codex"]).0);
    assert_eq!(fs::read_to_string(&file).unwrap(), new);
    assert!(run(h.path(), &["disconnect", "codex"]).0);
    assert_eq!(fs::read_to_string(&file).unwrap(), first);
}

#[test]
fn an_entry_for_something_else_is_shown_and_replaced() {
    let h = home();
    fs::create_dir_all(h.path().join("codex")).unwrap();
    let file = h.path().join("codex/config.toml");
    fs::write(
        &file,
        "[mcp_servers.dubsar]\ncommand = \"old\"\nargs = []\n",
    )
    .unwrap();
    assert!(
        run(h.path(), &["connect"])
            .1
            .contains("something else: old")
    );
    assert!(run(h.path(), &["connect", "codex"]).0);
    assert!(!fs::read_to_string(&file).unwrap().contains("\"old\""));
}

#[test]
fn what_cannot_be_read_is_left_alone() {
    let h = home();
    fs::create_dir_all(h.path().join("codex")).unwrap();
    let file = h.path().join("codex/config.toml");
    fs::write(&file, "model = = 3").unwrap();
    let (ok, text) = run(h.path(), &["connect", "codex"]);
    assert!(!ok && text.contains("left alone"), "{text}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "model = = 3");
    assert!(!run(h.path(), &["connect", "nonsense"]).0);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn the_claude_app_keeps_its_order() {
    let h = home();
    let dir = h.path().join("roaming/Claude");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("claude_desktop_config.json");
    let first = "{\n  \"zebra\": 1,\n  \"mcpServers\": {\n    \"z\": {\n      \"command\": \"z\"\n    },\n    \"a\": {\n      \"command\": \"a\"\n    }\n  },\n  \"ant\": 2\n}\n";
    fs::write(&file, first).unwrap();
    assert!(run(h.path(), &["connect", "claude-desktop"]).0);
    assert!(fs::read_to_string(&file).unwrap().contains("\"dubsar\""));
    assert!(run(h.path(), &["disconnect", "claude-desktop"]).0);
    assert_eq!(fs::read_to_string(&file).unwrap(), first);
}
