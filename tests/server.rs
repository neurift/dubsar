//! The server must never be noticeable except by its speed.
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Project(TempDir);

impl Project {
    /// A repository with a worktree, a plan directory, and two configs: with a server and without.
    fn new() -> Project {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let main = dir.join("main");
        write(&main, "src/gate.rs", "pub fn open_gate() {}\n");
        write(&main, "src/wall.rs", "pub fn build_wall() {}\n");
        write(dir, "plan/P.md", "# Plan\n\nThe gate is wooden.\n");
        git(dir, &["init", "-q", "-b", "main", "main"]);
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "first"]);
        git(
            &main,
            &["worktree", "add", "-q", "-b", "next", "../trees/next"],
        );
        let here = dir.to_string_lossy().replace('\\', "/");
        for (file, more) in [("direct", ""), ("server", "server=true\n")] {
            write(
                dir,
                &format!("{file}.toml"),
                &format!(
                    "database='{here}/{file}.db'\n{more}[[root]]\npath='{here}/plan'\nname='plan'\next=['md']\n[[repo]]\npath='{here}/main'\nname='main'\nworktree_name='{{}}'\ndirs=['src']\n"
                ),
            );
        }
        Project(t)
    }

    fn dir(&self) -> &Path {
        self.0.path()
    }

    fn command(&self, config: &str, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_dubsar"));
        c.arg("--config")
            .arg(self.dir().join(format!("{config}.toml")))
            .args(args)
            .current_dir(self.dir());
        c
    }

    fn run(&self, config: &str, args: &[&str]) -> String {
        let out = self.command(config, args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn is_served(&self) -> bool {
        self.run("server", &["status"])
            .contains("answered by the server")
    }

    fn wait_for_server(&self) {
        let began = Instant::now();
        while !self.is_served() {
            assert!(
                began.elapsed().as_secs() < 20,
                "no server: {}",
                fs::read_to_string(self.dir().join("server.server.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The same questions both ways, right now.
    fn compare(&self, after: &str) {
        for question in [
            &["ask", "open_gate"][..],
            &["ask", "wooden gate", "--docs"],
            &["ask", "drawbridge"],
            &["uses", "build_wall"],
            &["show", "build_wall"],
            &["show", "gate.rs"],
        ] {
            // the line about updated files differs by nature
            let answer = |config| -> String {
                self.run(config, question)
                    .lines()
                    .filter(|l| !l.contains("files updated") && !l.contains("another process"))
                    .map(|l| l.to_string() + "\n")
                    .collect()
            };
            assert_eq!(
                answer("server"),
                answer("direct"),
                "after {after}: {question:?}"
            );
        }
    }

    fn server_is_gone(&self) -> bool {
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir().join("server.server.lock"))
            .unwrap();
        lock.try_lock().is_ok()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        // a changed config ends the server
        let path = self.dir().join("server.toml");
        if let Ok(text) = fs::read_to_string(&path) {
            let _ = fs::write(path, text + "# end\n");
        }
        for _ in 0..100 {
            if self.server_is_gone() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn server_and_direct_answers_are_the_same_after_every_kind_of_change() {
    let p = Project::new();
    let dir = p.dir();
    let (main, next) = (dir.join("main"), dir.join("trees/next"));
    p.wait_for_server();
    p.compare("start");
    for i in 0..15 {
        write(
            &main,
            "src/gate.rs",
            &format!("// {i}\npub fn open_gate() {{ step_{i}(); }}\n"),
        );
        p.compare("edit in the main tree");
    }
    write(&next, "src/wall.rs", "pub fn build_wall() { higher(); }\n");
    p.compare("edit in a worktree");
    git(&next, &["commit", "-qam", "The drawbridge squeaks"]);
    p.compare("commit in a worktree");
    write(
        &main,
        "src/deep/er/drawbridge.rs",
        "pub fn drawbridge() {}\n",
    );
    p.compare("new directories");
    fs::remove_dir_all(main.join("src/deep")).unwrap();
    p.compare("removed directories");
    fs::remove_file(main.join("src/gate.rs")).unwrap();
    p.compare("deleted file");
    git(&main, &["checkout", "-q", "--", "src/gate.rs"]);
    p.compare("restored file");
    fs::rename(dir.join("plan"), dir.join("plan_moved")).unwrap();
    p.compare("moved root");
    fs::rename(dir.join("plan_moved"), dir.join("plan")).unwrap();
    write(
        dir,
        "plan/P.md",
        "# Plan\n\nThe wooden gate has a drawbridge.\n",
    );
    p.compare("root put back and changed");
    git(
        &main,
        &["worktree", "add", "-q", "-b", "third", "../elsewhere/third"],
    );
    let third = dir.join("elsewhere/third");
    write(
        &third,
        "src/gate.rs",
        "\n\npub fn open_gate() { third(); }\n",
    );
    p.compare("new worktree in a new place");
    write(
        &third,
        "src/gate.rs",
        "\n\n\npub fn open_gate() { third(2); }\n",
    );
    p.compare("edit in the new worktree");
    // the server must not hold on to a worktree
    git(
        &main,
        &["worktree", "remove", "--force", "../elsewhere/third"],
    );
    assert!(!third.exists());
    p.compare("removed worktree");
    git(&main, &["merge", "-q", "next"]);
    p.compare("merge");
    fs::rename(dir.join("trees/next"), dir.join("trees/gone")).unwrap();
    p.compare("moved worktree");
    let status = p.run("server", &["status"]);
    assert!(status.contains("the watcher missed 0 changes"), "{status}");
}

#[test]
fn one_server_for_many_and_nobody_needs_it() {
    let p = Project::new();
    for round in 0..3 {
        let agents: Vec<_> = (0..8)
            .map(|_| {
                p.command("server", &["ask", "open_gate", "--code"])
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for a in agents {
            let out = a.wait_with_output().unwrap();
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("open_gate (function)"),
                "round {round}: {out:?}"
            );
        }
    }
    p.wait_for_server();
    // a second one leaves at once
    let began = Instant::now();
    assert_eq!(p.run("server", &["serve"]), "");
    assert!(began.elapsed().as_secs() < 5);
    // questions go on while the server is replaced
    for i in 0..30 {
        if i % 10 == 5 {
            let path = p.dir().join("server.toml");
            let text = fs::read_to_string(&path).unwrap();
            fs::write(&path, text + "# touched\n").unwrap();
        }
        let out = p.run("server", &["ask", "open_gate", "--code"]);
        assert!(out.contains("open_gate (function)"), "{i}: {out}");
    }
    p.wait_for_server();
    // errors arrive as errors
    let out = p.command("server", &["doing", "x"]).output().unwrap();
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("who are you"));
}

#[test]
fn a_killed_server_is_not_noticed() {
    let p = Project::new();
    p.command("server", &["refresh"]).output().unwrap();
    // our own child, so that exactly this one can be killed
    let began = Instant::now();
    let mut server = loop {
        let mut child = p
            .command("server", &["serve"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(400));
        if child.try_wait().unwrap().is_none() {
            break child;
        }
        // another one runs: make it end
        let path = p.dir().join("server.toml");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text + "#\n").unwrap();
        std::thread::sleep(Duration::from_millis(400));
        assert!(began.elapsed().as_secs() < 20);
    };
    assert!(p.is_served());
    let asking: Vec<_> = (0..12)
        .map(|_| {
            p.command("server", &["ask", "open_gate", "--code"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    std::thread::sleep(Duration::from_millis(12));
    server.kill().unwrap();
    server.wait().unwrap();
    for a in asking {
        let out = a.wait_with_output().unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("open_gate (function)"),
            "{out:?}"
        );
    }
    p.wait_for_server();
}
