//! Small commands without a shell: they look, and there is no way to make them do more.
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

struct Project(TempDir);

impl Project {
    fn new() -> Project {
        let t = tempfile::tempdir().unwrap();
        let work = t.path().join("work");
        let here = t.path().to_string_lossy().replace('\\', "/");
        fs::create_dir_all(work.join("src/deep")).unwrap();
        fs::create_dir_all(work.join("vault")).unwrap();
        for (name, text) in [
            ("src/a.rs", "one\ntwo\nthree\n"),
            ("src/deep/b.rs", "x\n"),
            ("vault/plan.txt", "hidden\n"),
            (".env", "hidden\n"),
            ("api_token.txt", "hidden\n"),
        ] {
            fs::write(work.join(name), text).unwrap();
        }
        fs::write(t.path().join("outside.txt"), "hidden\n").unwrap();
        fs::write(
            t.path().join("p.toml"),
            format!("database='{here}/x.db'\n[[root]]\npath='{here}/work/src'\nname='src'\n[reflex]\ndirs=['{here}/work']\nprivate=['vault']\n"),
        )
        .unwrap();
        let p = Project(t);
        p.git(&["init", "-q", "-b", "main"]);
        p.git(&["add", "src", ".env"]);
        p.git(&["commit", "-qm", "first words"]);
        p
    }

    fn work(&self) -> std::path::PathBuf {
        self.0.path().join("work")
    }

    fn git(&self, args: &[&str]) {
        let done = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(self.work())
            .status();
        assert!(done.unwrap().success());
    }

    fn run_in(&self, dir: &Path, more: &[&str]) -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_dubsar"))
            .arg("--config")
            .arg(self.0.path().join("p.toml"))
            .arg("run")
            .args(more)
            .env_remove("DUBSAR_AGENT")
            .current_dir(dir)
            .output()
            .unwrap();
        let text = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(text).unwrap())
    }

    fn run(&self, more: &[&str]) -> String {
        let (good, text) = self.run_in(&self.work(), more);
        assert!(good, "{more:?}: {text}");
        text
    }
}

#[test]
fn it_looks() {
    let p = Project::new();
    assert_eq!(p.run(&["ls"]), "api_token.txt\nsrc/\nvault/\n");
    assert_eq!(p.run(&["ls src/*.rs"]), "a.rs\n");
    assert_eq!(p.run(&["find . *.rs"]), "src/a.rs\nsrc/deep/b.rs\n");
    assert_eq!(
        p.run(&["head -n 1 src/a.rs"]),
        "one\n(2 lines after this)\n"
    );
    assert_eq!(
        p.run(&["tail -1 a.rs", "--in", "src"]),
        "three\n(2 lines before this)\n"
    );
    assert!(p.run(&["wc -l src/a.rs"]).starts_with("3 lines, 14 B"));
    assert!(p.run(&["du src"]).contains("16 B  2 files in all"));
    assert!(p.run(&["git log --oneline -5"]).contains("first words"));
    assert!(p.run(&["git status --short"]).contains("?? api_token.txt"));
    assert!(p.run(&["git branch"]).contains("main"));
    let all = p.run(&["git log -1 --format=%s", "rm src/a.rs", "ls src"]);
    assert!(
        all.starts_with("$ git log -1 --format=%s\nfirst words\n$ rm src/a.rs\nREFUSED"),
        "{all}"
    );
    assert!(all.ends_with("$ ls src\na.rs\ndeep/\n"), "{all}");
    // PowerShell writes its logs like this
    let wide: Vec<u8> = "\u{feff}çok\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::write(p.work().join("log.txt"), wide).unwrap();
    assert_eq!(p.run(&["cat log.txt"]), "çok\n");
}

#[test]
fn it_only_looks() {
    let p = Project::new();
    let before = p.run(&[
        "git status --short",
        "git branch",
        "find . *",
        "git stash list",
    ]);
    let outside =
        p.0.path()
            .join("outside.txt")
            .to_string_lossy()
            .into_owned();
    for bad in [
        "rm src/a.rs",
        "ls > x",
        "ls | sh",
        "find . x -delete",
        "find . x -exec rm",
        "git commit -am x",
        "git branch new",
        "git branch -D main",
        "git tag v1",
        "git stash",
        "git stash drop",
        "git worktree add ../w",
        "git -c alias.x=!ls x",
        "git config user.name",
        "git remote -v",
        "git diff --output=x",
        "git log --outp=x",
        "git diff --ext-diff",
        "git diff --no-index src/a.rs src/deep/b.rs",
        "git diff ../outside.txt src/a.rs",
        "git diff -- ../outside.txt src/a.rs",
        "git log --format=%G?",
        "git show HEAD:.env",
        "git show HEAD:./.env",
        "git blame .env",
        "cat .env",
        "head src/../.env",
        "cat .git/config",
        "cat api_token.txt",
        "cat vault/plan.txt",
        "ls vault",
        "cat ../outside.txt",
        &format!("cat '{outside}'"),
        "ls ..",
        "wc ../outside.txt",
    ] {
        let (good, text) = p.run_in(&p.work(), &[bad]);
        assert!(!good, "{bad}: {text}");
        assert!(!text.contains("hidden"), "{bad}: {text}");
    }
    assert_eq!(
        before,
        p.run(&[
            "git status --short",
            "git branch",
            "find . *",
            "git stash list"
        ])
    );
    // a commit that touched a private file: the rest of it is shown
    let blob = Command::new("git")
        .args(["rev-parse", "HEAD:.env"])
        .current_dir(p.work())
        .output()
        .unwrap();
    let blob = String::from_utf8(blob.stdout).unwrap();
    assert!(
        !p.run_in(&p.work(), &[&format!("git show {}", blob.trim())])
            .0
    );
    fs::write(p.work().join(".env"), "hidden too\n").unwrap();
    fs::write(p.work().join("src/a.rs"), "one\nfour\n").unwrap();
    for (command, part) in [
        ("git show HEAD", "+two"),
        ("git log -p", "+two"),
        ("git diff", "+four"),
        ("git diff HEAD -- .", "+four"),
        ("git diff src", "+four"),
        ("git show HEAD:src/a.rs", "two"),
        ("git diff HEAD: --", "+four"),
    ] {
        let text = p.run(&[command]);
        assert!(
            text.contains(part) && !text.contains("hidden"),
            "{command}: {text}"
        );
    }
    // not from a directory that is not named either
    assert!(!p.run_in(p.0.path(), &["git status"]).0);
}

#[cfg(unix)]
#[test]
fn links_do_not_lead_out() {
    let p = Project::new();
    std::os::unix::fs::symlink(p.0.path().join("outside.txt"), p.work().join("src/way")).unwrap();
    std::os::unix::fs::symlink(p.0.path(), p.work().join("src/up")).unwrap();
    for bad in ["cat src/way", "ls src/up", "cat src/up/outside.txt"] {
        let (good, text) = p.run_in(&p.work(), &[bad]);
        assert!(!good && !text.contains("hidden"), "{bad}: {text}");
    }
    assert!(!p.run(&["find src *"]).contains("outside"));
}

#[test]
fn a_named_agent_hears_only_what_is_new() {
    let p = Project::new();
    for i in 0..30 {
        fs::write(p.work().join(format!("src/a_longer_name_{i}.rs")), "x").unwrap();
    }
    let ask = |agent: &str, more: &[&str]| {
        p.run(&[&["git status --short -uall", "--as", agent], more].concat())
    };
    let all = ask("ada", &[]);
    assert_eq!(all.lines().count(), 32);
    assert!(ask("ada", &[]).contains("the same 32 lines"));
    fs::remove_file(p.work().join("src/a_longer_name_3.rs")).unwrap();
    let news = ask("ada", &[]);
    assert!(news.contains("- ?? src/a_longer_name_3.rs"), "{news}");
    assert_eq!(news.lines().count(), 2, "{news}");
    // on request, for somebody else and for nobody in particular: everything
    for (agent, more) in [("ada", &["--full"][..]), ("ben", &[]), ("", &[]), ("", &[])] {
        assert_eq!(ask(agent, more).lines().count(), 31, "{agent}");
    }
}
