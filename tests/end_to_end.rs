//! The real program, real files, real git. Every test has its own temporary directory.
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use tempfile::TempDir;

fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn slashes(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn start(dir: &Path, args: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_dubsar"))
        .arg("--config")
        .arg(dir.join("dubsar.toml"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn finish(child: Child) -> String {
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn run(dir: &Path, args: &[&str]) -> String {
    finish(start(dir, args))
}

fn project() -> TempDir {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(
        dir,
        "a/speed.rs",
        "/// Speed limit of a player\npub fn speed_limit(v: f32) -> f32 { v.min(9.0) }\n",
    );
    write(
        dir,
        "b/speed.rs",
        "pub fn speed_limit() {}\npub fn caller() { speed_limit(); }\n",
    );
    write(
        dir,
        "plan/P.md",
        "# Plan\n\n## Bridge decision\nThe bridge is built of stone, no wood.\n\n## Köprü\nKöprü taştan yapılacak.\n",
    );
    write(
        dir,
        "dubsar.toml",
        &format!(
            "database='{0}/d.db'\n[[root]]\npath='{0}/a'\nname='a'\n[[root]]\npath='{0}/b'\nname='b'\n[[root]]\npath='{0}/plan'\nname='plan'\next=['md']\n",
            slashes(dir)
        ),
    );
    t
}

#[test]
fn same_file_name_in_two_roots_and_documents() {
    let t = project();
    let out = run(t.path(), &["uses", "speed_limit"]);
    assert!(
        out.contains("a/speed.rs") && out.contains("b/speed.rs"),
        "{out}"
    );
    let out = run(t.path(), &["ask", "what are bridges built of", "--docs"]);
    assert!(
        out.starts_with("DOC [") && out.contains("plan/P.md:3") && out.contains("stone"),
        "{out}"
    );
    let out = run(t.path(), &["ask", "köprünün yapılışı", "--docs"]);
    assert!(
        out.contains("plan/P.md:6") && out.contains("taştan"),
        "{out}"
    );
}

#[test]
fn exact_name_beats_its_parts() {
    let t = project();
    write(
        t.path(),
        "a/noise.rs",
        "/// limit limit speed speed\npub fn limit() { speed(); limit(); }\npub fn speed() { limit(); speed(); }\n",
    );
    write(t.path(), "b/my_tool.py", "print('hello')\n");
    let out = run(t.path(), &["ask", "speed_limit", "--code", "-n", "2"]);
    assert!(
        !out.contains("noise.rs") && out.contains("a/speed.rs:2  speed_limit (function)"),
        "{out}"
    );
    let out = run(t.path(), &["ask", "my_tool", "--code", "-n", "1"]);
    assert!(out.contains("b/my_tool.py:1"), "{out}");
}

#[test]
fn changed_and_deleted_files_are_seen_at_once() {
    let t = project();
    let dir = t.path();
    run(dir, &["refresh"]);
    write(dir, "a/speed.rs", "pub fn brand_new_gate_check() {}\n");
    let out = run(dir, &["ask", "brand_new_gate_check", "--code"]);
    assert!(
        out.contains("a/speed.rs:1") && out.contains("(1 files updated"),
        "{out}"
    );
    fs::remove_file(dir.join("b/speed.rs")).unwrap();
    let out = run(dir, &["uses", "speed_limit"]);
    assert!(out.contains("BY NAME speed_limit: 0 files"), "{out}");
}

#[test]
fn missing_root_warns_but_keeps_knowledge() {
    let t = project();
    let dir = t.path();
    run(dir, &["refresh"]);
    fs::rename(dir.join("b"), dir.join("b_moved")).unwrap();
    let out = run(dir, &["uses", "caller"]);
    assert!(
        out.contains("b/speed.rs") && out.contains("WARNING root not found"),
        "{out}"
    );
}

#[test]
fn eight_agents_at_once_from_an_empty_index() {
    let t = project();
    let dir = t.path();
    for i in 0..400 {
        write(
            dir,
            &format!("a/m{i}.rs"),
            &format!("/// part {i}\npub fn part_{i}() {{ speed_limit(1.0); }}\n"),
        );
    }
    for round in 0..3 {
        write(
            dir,
            "a/m7.rs",
            &format!("pub fn changed_{round}() {{ speed_limit(1.0); }}\n"),
        );
        let name = format!("changed_{round}");
        let agents: Vec<Child> = (0..8)
            .map(|_| start(dir, &["ask", &name, "--code"]))
            .collect();
        for out in agents.into_iter().map(finish) {
            assert!(
                out.contains("a/m7.rs:1") && !out.contains("WARNING"),
                "round {round}: {out}"
            );
        }
    }
    let out = run(dir, &["status"]);
    assert!(out.starts_with("403 files"), "{out}");
    let db = rusqlite::Connection::open(dir.join("d.db")).unwrap();
    let count = |q: &str| db.query_row(q, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(
        count("SELECT count(*) FROM posting WHERE section NOT IN (SELECT id FROM section)"),
        0,
        "orphan postings"
    );
    assert_eq!(
        count("SELECT count(*) FROM section WHERE file NOT IN (SELECT id FROM file)"),
        0,
        "orphan sections"
    );
    assert_eq!(
        db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A main tree with a worktree "next" that changed src/gate.rs.
fn repo_with_worktree() -> TempDir {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    let main = dir.join("main");
    write(&main, "src/gate.rs", "pub fn open_gate() {}\n");
    write(&main, "src/wall.rs", "pub fn build_wall() {}\n");
    git(dir, &["init", "-q", "-b", "main", "main"]);
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "first"]);
    git(&main, &["worktree", "add", "-q", "-b", "next", "../next"]);
    let next = dir.join("next");
    write(
        &next,
        "src/gate.rs",
        "// on the branch\npub fn open_gate() { ask_lock(); }\n",
    );
    git(&next, &["commit", "-qam", "branch"]);
    write(
        dir,
        "dubsar.toml",
        &format!(
            "database='{0}/d.db'\n[[repo]]\npath='{0}/main'\nname='main'\nworktree_name='{{}}'\ndirs=['src']\n",
            slashes(dir)
        ),
    );
    t
}

#[test]
fn worktree_hides_the_main_copy_until_merged() {
    let t = repo_with_worktree();
    let dir = t.path();
    let main = dir.join("main");
    let out = run(dir, &["ask", "open_gate", "--code"]);
    assert!(
        out.contains("next/src/gate.rs:2") && !out.contains("main/src/gate.rs"),
        "{out}"
    );
    let out = run(dir, &["ask", "build_wall", "--code"]);
    assert!(
        out.contains("main/src/wall.rs") && !out.contains("next/src/wall.rs"),
        "{out}"
    );
    git(&main, &["merge", "-q", "next"]);
    let out = run(dir, &["ask", "open_gate", "--code"]);
    assert!(
        out.contains("main/src/gate.rs:2") && !out.contains("next/"),
        "{out}"
    );
}

#[test]
fn newest_change_to_the_file_wins_not_the_newest_branch() {
    let t = repo_with_worktree();
    let dir = t.path();
    let (main, next, other) = (dir.join("main"), dir.join("next"), dir.join("other"));
    // "other" starts from "next", so both carry the same gate.rs
    git(
        &main,
        &["worktree", "add", "-q", "-b", "other", "../other", "next"],
    );
    std::thread::sleep(std::time::Duration::from_millis(1100)); // git dates have one second resolution
    write(
        &next,
        "src/gate.rs",
        "// newer\n\npub fn open_gate() { new_lock(); }\n",
    );
    git(&next, &["commit", "-qam", "newer gate"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&other, "src/roof.rs", "pub fn build_roof() {}\n");
    git(&other, &["add", "."]);
    git(&other, &["commit", "-qm", "newest branch, old gate"]);
    let out = run(dir, &["ask", "open_gate", "--code"]);
    assert!(
        out.contains("next/src/gate.rs:3") && !out.contains("other/src/gate.rs"),
        "{out}"
    );
    let out = run(dir, &["ask", "build_roof", "--code"]);
    assert!(out.contains("other/src/roof.rs"), "{out}");
}

#[test]
fn failing_git_keeps_worktree_files_and_warns() {
    let t = repo_with_worktree();
    let dir = t.path();
    run(dir, &["refresh"]);
    // a head that does not exist: same tree, but merge-base fails
    let log = dir.join("main/.git/worktrees/next/logs/HEAD");
    let zeros = "0".repeat(40);
    fs::write(
        &log,
        format!(
            "{zeros} {} t <t@example.com> 0 +0000\tbroken\n",
            "1".repeat(40)
        ),
    )
    .unwrap();
    let out = run(dir, &["ask", "open_gate", "--code"]);
    assert!(
        out.contains("WARNING git failed")
            && out.contains("next/src/gate.rs:2")
            && !out.contains("main/src/gate.rs"),
        "{out}"
    );
}

fn crate_with_two_handles(command: &str) -> TempDir {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(
        dir,
        "c/Cargo.toml",
        "[package]\nname='c'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(dir, "c/src/lib.rs", "pub mod a;\npub mod b;\n");
    write(
        dir,
        "c/src/a.rs",
        "pub struct Door;\nimpl Door {\n    pub fn handle(&self) {}\n}\npub struct Cup;\nimpl Cup {\n    pub fn handle(&self) {}\n}\n",
    );
    write(
        dir,
        "c/src/b.rs",
        "use crate::a::{Cup, Door};\npub fn go(d: Door, c: Cup) {\n    d.handle();\n    c.handle();\n    c.handle();\n}\n",
    );
    let toml = format!(
        "database='{0}/d.db'\n[[root]]\npath='{0}/c'\nname='c'\n[[analyze]]\npath='{0}/c'\nname='c'\n{command}\n",
        slashes(dir)
    );
    write(dir, "dubsar.toml", &toml);
    t
}

#[test]
fn exact_uses_separate_methods_with_the_same_name() {
    if Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let t = crate_with_two_handles("");
        let dir = t.path();
        let out = run(dir, &["analyze"]);
        assert!(out.contains("c: 3 files"), "{out}");
        let out = run(dir, &["uses", "Door::handle"]);
        assert!(
            out.contains("EXACT c::a::Door::handle (function), defined c/src/a.rs:3")
                && out.contains("c/src/b.rs:3\n")
                && !out.contains("Cup"),
            "{out}"
        );
        let out = run(dir, &["uses", "handle"]);
        assert!(
            out.contains("Cup::handle")
                && out.contains("c/src/b.rs:4,5")
                && !out.contains("BY NAME")
                && !out.contains("mean something else"),
            "{out}"
        );
        // the calling file changes: its uses are by name again, the definition is still exact
        write(
            dir,
            "c/src/b.rs",
            "use crate::a::Door;\n\n\npub fn go(d: Door) { d.handle(); }\n",
        );
        let out = run(dir, &["uses", "Door::handle"]);
        assert!(
            out.contains("EXACT")
                && out.contains("used in 0 files")
                && out.contains("BY NAME handle: 1 files")
                && out.contains("c/src/b.rs:4"),
            "{out}"
        );
    } else {
        eprintln!("skipped: rust-analyzer is not installed");
    }
}

#[test]
fn missing_or_failing_analyzer_falls_back_to_names() {
    for command in [
        "command=['no-such-analyzer']",
        "command=['git','no-such-command']",
    ] {
        let t = crate_with_two_handles(command);
        let failed = start(t.path(), &["analyze"]).wait_with_output().unwrap();
        assert!(
            !failed.status.success()
                && String::from_utf8_lossy(&failed.stderr).contains("analyzer"),
            "{failed:?}"
        );
        let out = run(t.path(), &["uses", "Door::handle"]);
        assert!(
            out.contains("BY NAME handle: 2 files") && out.contains("c/src/b.rs:3,4,5"),
            "{out}"
        );
    }
}

/// An "analyzer" that notes each start, takes two seconds and writes an empty result.
fn slow_analyzer(dir: &Path) -> String {
    let (file, text, shell) = if cfg!(windows) {
        (
            "slow.cmd",
            "@echo x>>\"%~dp0starts.txt\"\r\n@ping -n 3 127.0.0.1 >nul\r\n@type nul > \"%~1\"\r\n",
            "'cmd','/c'",
        )
    } else {
        (
            "slow.sh",
            "echo x >> \"$(dirname \"$0\")/starts.txt\"\nsleep 2\n: > \"$1\"\n",
            "'sh'",
        )
    };
    write(dir, file, text);
    format!(
        "command=[{shell},'{}','{{out}}']\nauto_minutes=30",
        dir.join(file).display()
    )
}

#[test]
fn background_analysis_starts_once_and_nobody_waits() {
    let t = crate_with_two_handles("");
    let dir = t.path();
    let toml = fs::read_to_string(dir.join("dubsar.toml")).unwrap() + &slow_analyzer(dir);
    write(dir, "dubsar.toml", &toml);
    let began = std::time::Instant::now();
    let agents: Vec<Child> = (0..8).map(|_| start(dir, &["uses", "handle"])).collect();
    for out in agents.into_iter().map(finish) {
        assert!(out.contains("BY NAME handle: 2 files"), "{out}");
    }
    assert!(
        began.elapsed().as_millis() < 1800,
        "answers waited for the analysis: {:?}",
        began.elapsed()
    );
    loop {
        let out = run(dir, &["status"]);
        if out.contains("WARNING the last background analysis failed")
            && !out.contains("an analysis is running")
        {
            break;
        }
        assert!(began.elapsed().as_secs() < 300, "{out}");
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert_eq!(
        fs::read_to_string(dir.join("starts.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn commit_message_leads_to_the_file() {
    let t = repo_with_worktree();
    let dir = t.path();
    write(
        &dir.join("next"),
        "src/gate.rs",
        "pub fn open_gate() { ask_lock(); wait(2); }\n",
    );
    git(
        &dir.join("next"),
        &["commit", "-qam", "Drawbridge no longer squeaks at night"],
    );
    let out = run(dir, &["ask", "squeaking drawbridge", "--code"]);
    assert!(out.contains("next/src/gate.rs"), "{out}");
    // later commits are added to what is known
    write(
        &dir.join("next"),
        "src/gate.rs",
        "pub fn open_gate() { ask_lock(); wait(3); }\n",
    );
    git(&dir.join("next"), &["commit", "-qam", "Hinges greased"]);
    for question in ["greased hinges", "squeaking drawbridge"] {
        let out = run(dir, &["ask", question, "--code"]);
        assert!(out.contains("next/src/gate.rs"), "{question}: {out}");
    }
}

#[test]
fn uncommitted_work_in_a_worktree_is_seen_at_once() {
    let t = repo_with_worktree();
    let dir = t.path();
    run(dir, &["refresh"]);
    write(
        &dir.join("next"),
        "src/wall.rs",
        "pub fn build_wall() { paint_it_red(); }\n",
    );
    write(
        &dir.join("next"),
        "src/tower.rs",
        "pub fn raise_tower() {}\n",
    );
    write(&dir.join("next"), ".gitignore", "ignored.rs\n");
    write(
        &dir.join("next"),
        "src/ignored.rs",
        "pub fn never_shown() {}\n",
    );
    let out = run(dir, &["ask", "build_wall", "--code"]);
    assert!(
        out.contains("next/src/wall.rs") && !out.contains("main/src/wall.rs"),
        "{out}"
    );
    let out = run(dir, &["ask", "raise_tower", "--code"]);
    assert!(out.contains("next/src/tower.rs"), "{out}");
    let out = run(dir, &["ask", "never_shown", "--code"]);
    assert!(!out.contains("ignored.rs"), "{out}");
    // undone: the main copy is back
    git(&dir.join("next"), &["checkout", "-q", "--", "src/wall.rs"]);
    let out = run(dir, &["ask", "build_wall", "--code"]);
    assert!(
        out.contains("main/src/wall.rs") && !out.contains("next/src/wall.rs"),
        "{out}"
    );
}

#[test]
fn exact_uses_inside_a_worktree() {
    if !Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("skipped: rust-analyzer is not installed");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    let main = dir.join("main");
    write(
        &main,
        "c/Cargo.toml",
        "[package]\nname='c'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        &main,
        "c/src/lib.rs",
        "pub mod a;\npub mod b;\npub mod d;\n",
    );
    write(&main, "c/src/a.rs", "pub fn handle() {}\n");
    write(&main, "c/src/b.rs", "pub fn go() { crate::a::handle(); }\n");
    write(
        &main,
        "c/src/d.rs",
        "pub fn stay() { crate::a::handle(); }\n",
    );
    write(&main, ".gitignore", "target\n");
    git(dir, &["init", "-q", "-b", "main", "main"]);
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "first"]);
    git(&main, &["worktree", "add", "-q", "-b", "next", "../next"]);
    let next = dir.join("next");
    write(
        &next,
        "c/src/b.rs",
        "pub struct Own;\nimpl Own {\n    pub fn handle(&self) {}\n}\npub fn go(o: Own) {\n    crate::a::handle();\n    o.handle();\n}\n",
    );
    git(&next, &["commit", "-qam", "own handle"]);
    write(
        dir,
        "dubsar.toml",
        &format!(
            "database='{0}/d.db'\n[[repo]]\npath='{0}/main'\nname='main'\nworktree_name='{{}}'\ndirs=['c/src']\n[[analyze]]\npath='{0}/main/c'\nname='main/c'\n",
            slashes(dir)
        ),
    );
    run(dir, &["analyze"]);
    let out = run(dir, &["uses", "handle"]);
    assert!(
        out.contains("BY NAME handle: 1 files") && out.contains("next/c/src/b.rs:3,6,7"),
        "{out}"
    );
    let out = run(dir, &["analyze", "next/c"]);
    assert!(out.contains("next/c: 4 files"), "{out}");
    let out = run(dir, &["uses", "handle"]);
    assert!(!out.contains("BY NAME"), "{out}");
    // the free function: used in the worktree's file and in the one that is the same in both trees
    let free = out
        .split("EXACT")
        .find(|p| p.contains("c::a::handle"))
        .unwrap();
    assert!(
        free.contains("main/c/src/a.rs:1")
            && free.contains("next/c/src/b.rs:6")
            && free.contains("main/c/src/d.rs:1"),
        "{out}"
    );
    let own = out
        .split("EXACT")
        .find(|p| p.contains("c::b::Own::handle"))
        .unwrap();
    assert!(
        own.contains("next/c/src/b.rs:3")
            && own.contains("next/c/src/b.rs:7")
            && !own.contains("d.rs"),
        "{out}"
    );
    // merged: the worktree's analysis is dropped with the next run
    git(&main, &["merge", "-q", "next"]);
    git(&main, &["worktree", "remove", "--force", "../next"]);
    run(dir, &["analyze"]);
    let out = run(dir, &["uses", "Own::handle"]);
    assert!(
        out.contains("EXACT") && out.contains("main/c/src/b.rs:7") && !out.contains("next/"),
        "{out}"
    );
}

#[test]
fn show_gives_the_code_itself() {
    let t = project();
    let dir = t.path();
    write(
        dir,
        "a/door.rs",
        "use std::fmt;\n\n/// Opens it.\n#[inline]\npub fn open() {\n    if true {\n        close();\n    }\n}\n\npub struct Door {\n    pub width: f32,\n}\n\nimpl fmt::Display for Door {\n    fn fmt(&self) {\n        open()\n    }\n}\n\nimpl Door {\n    fn close(&self) {}\n}\n\nimpl Cup {\n    fn close(&self) {}\n}\n",
    );
    write(
        dir,
        "b/sky.hlsl",
        "// fog density\nfloat3 FogAmount(float x)\n{\n  if (x > 0) { return x; }\n  return 0; // }\n}\n\nfloat after;\n",
    );
    write(
        dir,
        "b/tool.py",
        "@cache\ndef build(a):\n    return a\n\n\nclass Place:\n    def go(self):\n        pass\n",
    );
    run(dir, &["refresh"]);
    assert_eq!(
        run(dir, &["show", "open", "-n", "50"])
            .split("(4 files")
            .next(),
        Some(
            "a/door.rs:3-9  open (function)\n/// Opens it.\n#[inline]\npub fn open() {\n    if true {\n        close();\n    }\n}\n"
        )
    );
    let show = |what: &str| run(dir, &["show", what]);
    assert_eq!(
        show("Door::close"),
        "a/door.rs:22-22  Door::close (function)\n    fn close(&self) {}\n"
    );
    assert_eq!(
        show("width"),
        "a/door.rs:11-13  Door (struct)\npub struct Door {\n    pub width: f32,\n}\n"
    );
    assert!(show("close").contains("Cup::close"));
    assert_eq!(
        show("FogAmount"),
        "b/sky.hlsl:1-6  FogAmount (definition)\n// fog density\nfloat3 FogAmount(float x)\n{\n  if (x > 0) { return x; }\n  return 0; // }\n}\n"
    );
    assert_eq!(
        show("build"),
        "b/tool.py:1-3  build (function)\n@cache\ndef build(a):\n    return a\n"
    );
    assert_eq!(show("tool.py:7"), show("Place::go"));
    assert_eq!(
        show("b/tool.py:2-3"),
        "b/tool.py:2\ndef build(a):\n    return a\n"
    );
    let out = show("door.rs");
    assert!(
        out.starts_with("a/door.rs: 27 lines, 5 parts\n  3-9  open (function) | Opens it.\n"),
        "{out}"
    );
    let out = run(dir, &["show", "open", "-n", "2"]);
    assert!(
        out.ends_with("(5 more lines: show a/door.rs:5-9)\n"),
        "{out}"
    );
    assert!(show("P.md:4").contains("built of stone"));
    assert!(show("speed.rs").starts_with("2 files are called speed.rs"));
    assert!(show("no_such_thing").starts_with("nothing is called"));
    let out = run(dir, &["ask", "fog density", "--code", "--show"]);
    assert!(out.contains("return 0; // }"), "{out}");
}

#[test]
fn a_newer_index_is_refused_and_an_older_part_rebuilt_alone() {
    let t = project();
    let dir = t.path();
    run(dir, &["refresh"]);
    let db = rusqlite::Connection::open(dir.join("d.db")).unwrap();
    db.execute_batch(
        "INSERT INTO analysis VALUES('kept',1,1,1,''); UPDATE part SET version=1 WHERE name='index'",
    )
    .unwrap();
    let out = run(dir, &["uses", "speed_limit"]);
    assert!(out.contains("(3 files updated"), "{out}");
    let kept = || {
        db.query_row("SELECT count(*) FROM analysis", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(kept(), 1);
    for change in [
        "UPDATE part SET version=99 WHERE name='exact'",
        "PRAGMA user_version=99",
    ] {
        db.execute_batch(change).unwrap();
        let refused = start(dir, &["status"]).wait_with_output().unwrap();
        assert!(
            !refused.status.success()
                && String::from_utf8_lossy(&refused.stderr).contains("newer version"),
            "{refused:?}"
        );
        assert_eq!(kept(), 1);
    }
}

#[test]
fn impact_names_the_functions_and_the_companions() {
    if !Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("skipped: rust-analyzer is not installed");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    let main = dir.join("main");
    write(
        &main,
        "c/Cargo.toml",
        "[package]\nname='c'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(&main, "c/src/lib.rs", "pub mod a;\npub mod b;\n");
    write(
        &main,
        "c/src/a.rs",
        "pub trait Opens {\n    fn open_it(&self);\n}\npub struct Door;\nimpl Opens for Door {\n    fn open_it(&self) { slam_door(); }\n}\npub fn slam_door() {}\n",
    );
    write(
        &main,
        "c/src/b.rs",
        "use crate::a::Opens;\npub fn go(o: &dyn Opens) {\n    o.open_it();\n    crate::a::slam_door();\n}\n#[test]\nfn tries() { crate::a::slam_door(); }\n",
    );
    write(
        &main,
        "c/src/door.hlsl",
        "float slam_door(float x)\n{\n  return x;\n}\n",
    );
    write(&main, ".gitignore", "target\n");
    git(dir, &["init", "-q", "-b", "main", "main"]);
    for i in 0..3 {
        write(&main, "c/src/table.py", &format!("rows = {i}\n"));
        let a = fs::read_to_string(main.join("c/src/a.rs")).unwrap();
        write(&main, "c/src/a.rs", &(a + "// more\n"));
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", &format!("step {i}")]);
    }
    write(
        dir,
        "plan/P.md",
        "# Doors\n\n## Noise\nslam_door must stay silent.\n",
    );
    write(
        dir,
        "dubsar.toml",
        &format!(
            "database='{0}/d.db'\n[[repo]]\npath='{0}/main'\nname='main'\nworktree_name='{{}}'\ndirs=['c/src']\n[[root]]\npath='{0}/plan'\nname='plan'\next=['md']\n[[analyze]]\npath='{0}/main/c'\nname='main/c'\n",
            slashes(dir)
        ),
    );
    run(dir, &["analyze"]);
    let out = run(dir, &["impact", "slam_door"]);
    for expected in [
        "main/c/src/a.rs:6 in Door::open_it\n",
        "main/c/src/b.rs:4 in go\n",
        "in tries (test)\n",
        "3 places in 2 files, 1 of them tests",
        "main/c/src/table.py (3 of 3 commits)",
        "plan/P.md:3 § Noise",
    ] {
        assert!(out.contains(expected), "{expected}\n---\n{out}");
    }
    let out = run(dir, &["impact", "Door::open_it"]);
    assert!(
        out.contains("THROUGH THE TRAIT Opens (may reach this one): 1 places")
            && out.contains("main/c/src/b.rs:3 in go"),
        "{out}"
    );
    let out = run(dir, &["impact", "Opens::open_it"]);
    assert!(
        out.contains("IMPLEMENTED in 1 places:\n  main/c/src/a.rs:6 Door::open_it"),
        "{out}"
    );
    let out = run(dir, &["impact", "a.rs"]);
    assert!(out.contains("::slam_door, 2 places in 1 files"), "{out}");
}

#[test]
fn agents_hear_of_each_other() {
    let t = repo_with_worktree();
    let dir = t.path();
    let refused = start(dir, &["doing", "x"]).wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&refused.stderr).contains("who are you"));
    // two agents claim the same file at the same moment, one by its name in the worktree, one by its full path
    let full = slashes(&dir.join("main/src/gate.rs"));
    let both = [
        start(
            dir,
            &[
                "doing",
                "new hinges",
                "--file",
                "next/src/gate.rs",
                "--as",
                "ada",
            ],
        ),
        start(dir, &["doing", "new lock", "--file", &full, "--as", "ben"]),
    ]
    .map(finish);
    let warned = both
        .iter()
        .filter(|o| o.contains("NOTE from agent"))
        .count();
    assert_eq!(warned, 1, "{both:?}");
    let out = run(dir, &["show", "open_gate", "--as", "ada"]);
    assert!(
        out.contains("NOTE from agent \"ben\", just now, is working on this: new lock")
            && !out.contains("new hinges"),
        "{out}"
    );
    let out = run(dir, &["ask", "open_gate", "--code"]);
    assert!(
        out.contains("new lock") && out.contains("new hinges"),
        "{out}"
    );
    let out = run(dir, &["ask", "build_wall", "--code"]);
    assert!(!out.contains("NOTE"), "{out}");
    // a new claim replaces the old one, a directory covers what is in it
    let out = run(
        dir,
        &["doing", "all walls", "--file", "main/src", "--as", "ben"],
    );
    assert!(
        out.contains("new hinges") && out.contains("for main/src, for 4 hours"),
        "{out}"
    );
    let out = run(dir, &["show", "build_wall"]);
    assert!(
        out.contains("all walls") && !out.contains("new lock"),
        "{out}"
    );
    run(
        dir,
        &[
            "tried",
            "a wooden gate, it rots",
            "--file",
            "src/gate.rs",
            "--as",
            "ben",
        ],
    );
    run(dir, &["done", "--as", "ben"]);
    let out = run(dir, &["impact", "open_gate", "--as", "cem"]);
    assert!(
        out.contains("tried without success: a wooden gate, it rots") && !out.contains("all walls"),
        "{out}"
    );
    let out = run(dir, &["notes", "wooden"]);
    assert!(
        out.contains("main/src/gate.rs") && !out.contains("hinges"),
        "{out}"
    );
    // the index can be thrown away, the journal stays
    fs::remove_file(dir.join("d.db")).unwrap();
    let out = run(dir, &["notes"]);
    assert!(out.contains("wooden") && out.contains("hinges"), "{out}");
    // expired and orphaned claims are gone
    let db = rusqlite::Connection::open(dir.join("d.journal.db")).unwrap();
    db.execute(
        "UPDATE note SET tree='C:/no/such/tree' WHERE agent='ada'",
        [],
    )
    .unwrap();
    db.execute("UPDATE note SET expires=1 WHERE kind='tried'", [])
        .unwrap();
    assert_eq!(run(dir, &["notes"]), "no notes\n");
    db.execute_batch("PRAGMA user_version=99").unwrap();
    let refused = start(dir, &["notes"]).wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&refused.stderr).contains("newer version"));
}

#[test]
fn another_worktrees_version_is_announced() {
    let t = repo_with_worktree();
    let dir = t.path();
    git(
        &dir.join("main"),
        &["worktree", "add", "-q", "-b", "other", "../other"],
    );
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(
        &dir.join("other"),
        "src/gate.rs",
        "pub fn open_gate() { other_lock(); }\n",
    );
    assert!(!run(dir, &["show", "open_gate"]).contains("ANOTHER"));
    let out = run(dir, &["impact", "open_gate"]);
    assert!(
        out.contains("ANOTHER VERSION of src/gate.rs is in next (committed, not merged"),
        "{out}"
    );
    // once "other" has the work of "next" in its history there is nothing to announce
    git(&dir.join("other"), &["commit", "-qam", "own"]);
    git(&dir.join("other"), &["merge", "-q", "-s", "ours", "next"]);
    assert!(!run(dir, &["impact", "open_gate"]).contains("ANOTHER"));
    // somebody edits an older copy right now
    write(
        &dir.join("next"),
        "src/gate.rs",
        "pub fn open_gate() { in_progress(); }\n",
    );
    let time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let file = fs::File::options()
        .write(true)
        .open(dir.join("next/src/gate.rs"))
        .unwrap();
    file.set_modified(time).unwrap();
    let out = run(dir, &["show", "open_gate"]);
    assert!(
        out.contains("other_lock")
            && out.contains("is in next (being edited, not committed yet, 60 min ago"),
        "{out}"
    );
}

fn record(dir: &Path, inside: &str, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_dubsar"))
        .arg("--config")
        .arg(dir.join("dubsar.toml"))
        .args(args)
        .current_dir(dir.join(inside))
        .output()
        .unwrap()
}

#[test]
fn proof_holds_only_for_the_code_it_ran_on() {
    let t = repo_with_worktree();
    let dir = t.path();
    let next = dir.join("next");
    let proof = || run(dir, &["proof", "gate"]);
    let check = [
        "record",
        "--label",
        "gate check",
        "--",
        "git",
        "grep",
        "-c",
        "open_gate",
    ];
    let out = record(dir, "next/src", &check);
    assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("gate.rs:1"));
    let out = proof();
    assert!(
        out.starts_with("PASSED, just now, 0 s; HOLDS") && out.contains("> gate.rs:1"),
        "{out}"
    );
    // outside the directory it ran in
    write(&next, "notes.txt", "x");
    assert!(proof().contains("HOLDS"));
    write(&next, "src/wall.rs", "pub fn build_wall() { higher(); }\n");
    let out = proof();
    assert!(
        out.contains("STALE, 1 files changed since: wall.rs"),
        "{out}"
    );
    // recorded on uncommitted code: committing exactly that changes nothing
    record(dir, "next/src", &check);
    let out = proof();
    assert!(
        out.contains("HOLDS") && out.contains("+ 1 uncommitted"),
        "{out}"
    );
    git(&next, &["add", "."]);
    git(&next, &["commit", "-qm", "higher"]);
    assert!(proof().contains("HOLDS"), "{}", proof());
    fs::remove_file(next.join("src/wall.rs")).unwrap();
    assert!(proof().contains("STALE"));
    git(&next, &["checkout", "-q", "--", "."]);
    assert!(proof().contains("HOLDS"));
    // a failing check keeps its exit code
    let out = record(
        dir,
        "next/src",
        &[
            "record",
            "--label",
            "gate check",
            "--",
            "git",
            "grep",
            "no_such_thing",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(proof().starts_with("FAILED (exit code 1)"));
    // the check itself changes a file
    record(
        dir,
        "next/src",
        &[
            "record",
            "--label",
            "gate check",
            "--",
            "git",
            "mv",
            "gate.rs",
            "door.rs",
        ],
    );
    assert!(proof().contains("PROVES NOTHING"), "{}", proof());
    run(
        dir,
        &[
            "report",
            "gate seen open on machine 4",
            "--as",
            "ada",
            "--commit",
            "abc",
        ],
    );
    assert!(
        proof().starts_with("REPORTED by agent \"ada\", just now, on abc, not checked by dubsar")
    );
    let out = record(
        dir,
        ".",
        &["record", "--label", "outside", "--", "git", "--version"],
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("not in a git tree"));
}

/// Tests and servers may leave a process behind that keeps the output open.
#[test]
fn record_does_not_wait_for_what_the_command_left_behind() {
    let t = project();
    let dir = t.path();
    let began = std::time::Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_dubsar"))
        .arg("--config")
        .arg(dir.join("dubsar.toml"))
        .args(["record", "--label", "leaves", "--"])
        .args(if cfg!(windows) {
            ["cmd", "/c", "echo 3 passed& start /b ping -n 9 127.0.0.1"]
        } else {
            ["sh", "-c", "echo 3 passed; sleep 9 &"]
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert!(began.elapsed().as_secs() < 6, "{:?}", began.elapsed());
    assert!(run(dir, &["proof", "leaves"]).contains("> 3 passed"));
}

#[test]
fn grep_searches_what_the_index_knows() {
    let t = repo_with_worktree();
    let dir = t.path();
    let out = run(dir, &["grep", r"ask_\w+\("]);
    assert!(
        out.starts_with("1 lines in 1 of 2 files\n")
            && out.contains("next/src/gate.rs:2 in open_gate | pub fn open_gate() { ask_lock(); }"),
        "{out}"
    );
    // the outdated copy in the main tree is not searched
    let out = run(dir, &["grep", "open_gate"]);
    assert!(!out.contains("main/src/gate.rs"), "{out}");
    let out = run(dir, &["grep", "pub fn", "--in", "wall"]);
    assert!(out.starts_with("1 lines in 1 of 1 files"), "{out}");
    let out = run(dir, &["grep", "open_gate("]);
    assert!(
        out.contains("searched as plain text") && out.contains("gate.rs:2"),
        "{out}"
    );
}

#[test]
fn a_forgotten_claim_stops_warning() {
    let t = project();
    let dir = t.path();
    let args = ["doing", "new limit", "--file", "a/speed.rs", "--as", "ada"];
    run(dir, &args);
    let age = |minutes: i64| {
        let time =
            std::time::SystemTime::now() - std::time::Duration::from_secs(minutes as u64 * 60);
        let file = fs::File::options()
            .write(true)
            .open(dir.join("a/speed.rs"))
            .unwrap();
        file.set_modified(time).unwrap();
        rusqlite::Connection::open(dir.join("d.journal.db"))
            .unwrap()
            .execute("UPDATE note SET time=time-?1", [minutes * 60])
            .unwrap();
    };
    age(20);
    assert!(run(dir, &["show", "a/speed.rs"]).contains("new limit"));
    age(40);
    assert!(!run(dir, &["show", "a/speed.rs"]).contains("new limit"));
    assert!(run(dir, &["notes"]).contains("probably over"));
    // the file moves again: so does the claim
    write(dir, "a/speed.rs", "pub fn speed_limit() {}\n");
    assert!(run(dir, &["show", "a/speed.rs"]).contains("new limit"));
}

#[test]
fn rename_changes_what_is_meant_and_nothing_else() {
    if !Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("skipped: rust-analyzer is not installed");
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let dir = t.path();
    write(
        dir,
        "c/Cargo.toml",
        "[package]\nname='c'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(dir, "c/src/lib.rs", "pub mod a;\npub mod b;\n");
    let a = "// şığ handle\npub trait Opens {\n    fn open_it(&self) -> u8;\n}\npub struct Door {\n    pub size: u8,\n}\nimpl Door {\n    pub fn handle(&self) -> u8 { self.size }\n    pub fn new(size: u8) -> Self { Self { size } }\n}\npub struct Cup;\nimpl Cup {\n    pub fn handle(&self) -> u8 { 7 }\n}\nimpl Opens for Door {\n    fn open_it(&self) -> u8 { self.handle() }\n}\nimpl Opens for Cup {\n    fn open_it(&self) -> u8 { self.handle() }\n}\n#[cfg(windows_never)]\nfn off(d: Door) { d.handle(); }\n";
    let b = "use crate::a::{Cup, Door, Opens};\nuse crate::a::Door as Gate;\npub fn go(d: &Door, c: &Cup) -> u8 {\n    let ö = \"ğ\"; let _ = ö; d.handle() + c.handle() + d.handle()\n}\npub fn all(o: &dyn Opens, g: Gate) -> u8 {\n    let Door { size } = g;\n    o.open_it() + size\n}\n#[test]\nfn works() {\n    assert_eq!(go(&Door::new(3), &Cup), 13);\n    assert_eq!(all(&Cup, Door { size: 1 }), 8);\n}\n";
    write(dir, "c/src/a.rs", a);
    write(dir, "c/src/b.rs", b);
    write(
        dir,
        "dubsar.toml",
        &format!(
            "database='{0}/d.db'\n[[root]]\npath='{0}/c'\nname='c'\n[[analyze]]\npath='{0}/c'\nname='c'\n",
            slashes(dir)
        ),
    );
    let read = |f: &str| fs::read_to_string(dir.join("c/src").join(f)).unwrap();
    let rename = |args: &[&str]| run(dir, &[&["rename", "--in", "c"], args].concat());
    let refused = |args: &[&str]| {
        let out = start(dir, &[&["rename", "--in", "c"], args].concat())
            .wait_with_output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert_eq!((read("a.rs"), read("b.rs")), (a.to_string(), b.to_string()));
        String::from_utf8(out.stderr).unwrap()
    };
    // shown only
    let out = rename(&["Door::handle", "grip"]);
    assert!(
        out.contains("4 places in 2 files") && out.contains("nothing was changed yet"),
        "{out}"
    );
    assert!(
        out.contains("a.rs:1 [comment]") && out.contains("a.rs:23 [code]"),
        "{out}"
    );
    assert_eq!((read("a.rs").as_str(), read("b.rs").as_str()), (a, b));
    assert!(refused(&["handle", "grip"]).contains("2 things are called handle"));
    assert!(refused(&["Door::open_it", "unlock"]).contains("rename Opens::open_it"));
    assert!(refused(&["Door::handle", "new"]).contains("exists already"));
    assert!(refused(&["Door::handle", "fn"]).contains("cannot be a name"));
    assert!(refused(&["c::a", "z"]).contains("module"));
    for step in [
        ["Door::handle", "grip"],
        ["Opens::open_it", "unlock"],
        ["Door::size", "width"],
        ["Door", "Portal"],
    ] {
        let out = rename(&[&step[..], &["--apply"]].concat());
        assert!(out.contains("DONE"), "{out}");
    }
    let (a, b) = (read("a.rs"), read("b.rs"));
    assert!(
        b.contains("d.grip() + c.handle() + d.grip()")
            && b.contains("let Portal { width: size } = g;")
            && b.contains("use crate::a::Portal as Gate;")
            && a.contains("Self { width: size }")
            && a.contains("// şığ handle"),
        "{a}\n{b}"
    );
    // the compiler has the last word
    let test = Command::new("cargo")
        .args(["test", "-q", "--offline"])
        .current_dir(dir.join("c"))
        .output()
        .unwrap();
    assert!(
        test.status.success(),
        "{}\n{a}\n{b}",
        String::from_utf8_lossy(&test.stderr)
    );
}

#[test]
fn a_file_deleted_in_a_worktree_is_announced() {
    let t = repo_with_worktree();
    let dir = t.path();
    let (main, next) = (dir.join("main"), dir.join("next"));
    write(&main, "src/fresh.rs", "pub fn only_here() {}\n");
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "fresh"]);
    fs::remove_file(next.join("src/wall.rs")).unwrap();
    let show = |name: &str| run(dir, &["show", name]);
    let out = show("build_wall");
    assert!(
        out.contains("DELETED in next: src/wall.rs (not committed yet)"),
        "{out}"
    );
    git(&next, &["commit", "-qam", "no walls"]);
    let out = show("build_wall");
    assert!(
        out.contains("DELETED in next: src/wall.rs (not merged, just now)"),
        "{out}"
    );
    // not there yet is not deleted
    assert!(!show("only_here").contains("DELETED"));
    // brought back
    write(&next, "src/wall.rs", "pub fn build_wall() {}\n");
    git(&next, &["add", "."]);
    git(&next, &["commit", "-qm", "walls"]);
    assert!(!show("build_wall").contains("DELETED"));
}
