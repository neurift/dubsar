//! Setting up and updating, with a release made of files next to the test.
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Place(tempfile::TempDir);

impl Place {
    fn new() -> Place {
        let p = Place(tempfile::tempdir().unwrap());
        fs::create_dir_all(p.dir("release")).unwrap();
        fs::create_dir_all(p.dir("installed")).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_dubsar"), p.program()).unwrap();
        p
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn program(&self) -> PathBuf {
        self.dir("installed").join("dubsar.exe")
    }

    fn run(&self, words: &[&str]) -> (bool, String) {
        let from = self.dir("release").to_string_lossy().replace('\\', "/");
        let out = Command::new(self.program())
            .args(words)
            .current_dir(self.0.path())
            .env("LOCALAPPDATA", self.dir("data"))
            .env("XDG_DATA_HOME", self.dir("data"))
            .env("HOME", self.dir("data"))
            .env_remove("DUBSAR_CONFIG")
            .env(
                "DUBSAR_UPDATE_FROM",
                format!("file:///{}", from.trim_start_matches('/')),
            )
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (out.status.success(), text(&out.stdout) + &text(&out.stderr))
    }

    /// Every system's name gets the same content, so the test need not know which one it runs on.
    fn release(&self, version: &str, content: &[u8], sum_of: &[u8]) {
        let sum: String = Sha256::digest(sum_of)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut list = format!("version {version}\n");
        for name in [
            "dubsar-windows-x64.exe",
            "dubsar-linux-x64",
            "dubsar-macos-arm64",
            "dubsar-macos-x64",
        ] {
            fs::write(self.dir("release").join(name), content).unwrap();
            list += &format!("{sum}  {name}\n");
        }
        fs::write(self.dir("release/release.txt"), list).unwrap();
    }

    fn files(&self) -> usize {
        fs::read_dir(self.dir("installed")).unwrap().count()
    }
}

fn bytes(p: &Path) -> Vec<u8> {
    fs::read(p).unwrap()
}

#[test]
fn only_a_whole_working_newer_version_is_installed() {
    let p = Place::new();
    let mine = bytes(&p.program());
    assert!(!p.run(&["update"]).0, "there is no release yet");
    p.release("0.0.1", b"old", b"old");
    let (ok, text) = p.run(&["update"]);
    assert!(ok && text.contains("newest"), "{text}");
    p.release("99.0.0", b"broken downl", b"broken download");
    let (ok, text) = p.run(&["update"]);
    assert!(!ok && text.contains("damaged"), "{text}");
    // complete, but it says it is another version than promised
    p.release("99.0.0", &mine, &mine);
    let (ok, text) = p.run(&["update"]);
    assert!(!ok && text.contains("does not run"), "{text}");
    assert_eq!(bytes(&p.program()), mine);
    assert_eq!(p.files(), 1, "something was left behind");
    assert!(p.run(&["--version"]).1.starts_with("dubsar "));
}

#[test]
fn init_is_enough_to_start() {
    let p = Place::new();
    let project = p.dir("my game");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("src/gate.rs"),
        "/// Opens the gate\npub fn open_gate() {}\n",
    )
    .unwrap();
    fs::write(project.join("PLAN.md"), "# Plan\n\nThe gate is wooden.\n").unwrap();
    let (ok, text) = p.run(&["init", "my game"]);
    assert!(ok && text.contains("is ready"), "{text}");
    let config = project.join("dubsar.toml").to_string_lossy().into_owned();
    let ask = |q: &str| p.run(&["--config", &config, "ask", q]).1;
    // no background process may outlive the test
    let quiet = fs::read_to_string(&config)
        .unwrap()
        .replace("server = true", "server = false");
    fs::write(&config, quiet).unwrap();
    assert!(
        ask("gate opens").contains("my game/src/gate.rs:2"),
        "{}",
        ask("gate opens")
    );
    assert!(ask("wooden").contains("my game/PLAN.md"));
    let (ok, text) = p.run(&["init", "my game"]);
    assert!(!ok && text.contains("already"), "{text}");
}
