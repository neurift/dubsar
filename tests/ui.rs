//! The window: what it shows is counted correctly, what it writes is safe, and nobody else gets in.
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct Window {
    dir: TempDir,
    server: Child,
    port: String,
    key: String,
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn dubsar(dir: &TempDir) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_dubsar"));
    c.arg("--config").arg(dir.path().join("project.toml"));
    c.current_dir(dir.path());
    c
}

impl Window {
    fn open() -> Window {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().to_string_lossy().replace('\\', "/");
        fs::create_dir_all(dir.path().join("src")).unwrap();
        let filler: String = (0..400)
            .map(|n| format!("const PLANK_{n}: u32 = {n};\n"))
            .collect();
        let gate = format!("pub fn open_gate() {{}}\n\n{filler}\npub fn close_gate() {{}}\n");
        fs::write(dir.path().join("src/gate.rs"), gate).unwrap();
        fs::write(
            dir.path().join("src/wall.rs"),
            "pub fn guard() {\n    open_gate();\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("project.toml"),
            format!("# my own remark\ndatabase='{here}/x.db'\n\n[[root]] # the code\npath='{here}/src'\nname='src'\n"),
        )
        .unwrap();
        assert!(
            dubsar(&dir)
                .arg("refresh")
                .output()
                .unwrap()
                .status
                .success()
        );
        let server = dubsar(&dir)
            .arg("ui-serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let began = Instant::now();
        let address = loop {
            let text = fs::read_to_string(dir.path().join("x.ui.address")).unwrap_or_default();
            if text.contains('#') {
                break text;
            }
            assert!(began.elapsed().as_secs() < 20, "the window did not start");
            std::thread::sleep(Duration::from_millis(30));
        };
        let (host, key) = address.split_once("/#").unwrap();
        let port = host.rsplit(':').next().unwrap().to_string();
        let key = key.to_string();
        Window {
            dir,
            server,
            port,
            key,
        }
    }

    fn raw(&self, first: &str, headers: &str, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(format!("127.0.0.1:{}", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(
            s,
            "{first} HTTP/1.1\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, body.to_string())
    }

    fn own_headers(&self) -> String {
        format!(
            "Host: 127.0.0.1:{}\r\nX-Dubsar-Key: {}\r\n",
            self.port, self.key
        )
    }

    fn get(&self, path: &str) -> Value {
        let (status, body) = self.raw(&format!("GET /api/{path}"), &self.own_headers(), "");
        assert_eq!(status, 200, "{path}: {body}");
        serde_json::from_str(&body).unwrap()
    }

    fn set(&self, change: Value) -> (u16, String) {
        self.raw(
            "POST /api/settings",
            &self.own_headers(),
            &change.to_string(),
        )
    }

    fn config(&self) -> String {
        fs::read_to_string(self.dir.path().join("project.toml")).unwrap()
    }
}

#[test]
fn nobody_else_gets_in() {
    let w = Window::open();
    let host = format!("Host: 127.0.0.1:{}\r\n", w.port);
    let key = format!("X-Dubsar-Key: {}\r\n", w.key);
    // the page itself says nothing about the project
    let (status, page) = w.raw("GET /", &host, "");
    assert_eq!(status, 200);
    assert!(page.contains("<title>Dubsar</title>"));
    assert!(!page.contains(&w.key));
    for (what, headers) in [
        ("no key", host.clone()),
        (
            "wrong key",
            format!("{host}X-Dubsar-Key: {}\r\n", "0".repeat(32)),
        ),
        (
            "another name for this address",
            format!("Host: evil.example:{}\r\n{key}", w.port),
        ),
        (
            "another page",
            format!("{host}{key}Origin: https://evil.example\r\n"),
        ),
        ("no host", key.clone()),
    ] {
        for request in ["GET /api/map", "POST /api/settings"] {
            let before = w.config();
            let body = json!({"set": "server", "value": true}).to_string();
            assert_eq!(w.raw(request, &headers, &body).0, 403, "{what}: {request}");
            assert_eq!(w.config(), before);
        }
    }
    assert_eq!(w.raw("GET /api/secret", &w.own_headers(), "").0, 404);
}

#[test]
fn the_map_and_the_files_are_real() {
    let w = Window::open();
    let map = w.get("map");
    let files: Vec<&str> = map["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f[0].as_str().unwrap())
        .collect();
    assert_eq!(files, ["src/gate.rs", "src/wall.rs"]);
    assert_eq!(map["links"], json!([[0, 1, 1]]));
    let file = w.get("file?path=src%2Fgate.rs");
    assert_eq!(file["used_by"], json!([[1, "src/wall.rs"]]));
    let code = w.get("code?path=src/wall.rs&line=2");
    assert_eq!(code["name"], "guard");
    assert_eq!(code["lines"][1], "    open_gate();");
    let hits = w.get("find?q=close_gate");
    assert_eq!(hits["hits"][0]["path"], "src/gate.rs");
    // only files of the index can be read, whatever the path says
    for path in ["../project.toml", "project.toml", "src/../project.toml"] {
        let request = format!("GET /api/code?path={path}&line=1");
        assert_eq!(w.raw(&request, &w.own_headers(), "").0, 422, "{path}");
    }
}

#[test]
fn savings_are_counted_once_and_never_for_searches() {
    let w = Window::open();
    let run = |agent: &str, args: &[&str]| {
        let out = dubsar(&w.dir)
            .args(["--as", agent])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        out.stdout.len() as i64
    };
    run("scribe", &["ask", "gate"]);
    assert_eq!(w.get("live")["all"]["saved_tokens"], 0);
    let printed = run("scribe", &["show", "open_gate"]);
    // one word is a name, and names need no learning
    assert_eq!(w.get("learned")["path_count"], 0);
    run("clerk", &["ask", "wooden entrance creaks"]);
    run("clerk", &["impact", "src/wall.rs"]);
    assert_eq!(w.get("learned")["paths"][0]["path"], "src/wall.rs");
    let size = w.get("file?path=src/gate.rs")["size"].as_i64().unwrap();
    let live = w.get("live");
    let saved = live["today"]["saved_tokens"].as_i64().unwrap();
    assert!(
        (saved - (size - printed) / 4).abs() <= 2,
        "{saved} for a file of {size} bytes and an answer of {printed}"
    );
    // the rest of the same file is not saved a second time
    run("scribe", &["show", "close_gate"]);
    assert!(w.get("live")["today"]["saved_tokens"].as_i64().unwrap() <= saved);
    // another agent would have had to read it too
    run("mason", &["show", "close_gate"]);
    assert!(w.get("live")["today"]["saved_tokens"].as_i64().unwrap() > saved);
    let live = w.get("live");
    assert_eq!(live["today"]["questions"], 6);
    assert_eq!(live["events"][0]["agent"], "scribe");
    assert_eq!(live["events"][1]["paths"], json!(["src/gate.rs"]));
    let newest = live["newest"].as_i64().unwrap();
    assert_eq!(w.get(&format!("live?after={newest}"))["events"], json!([]));
}

#[test]
fn settings_keep_the_file_readable() {
    let w = Window::open();
    let here = w.dir.path().to_string_lossy().replace('\\', "/");
    let first = w.config();
    let plan = w.dir.path().join("plan");
    fs::create_dir_all(&plan).unwrap();
    fs::write(plan.join("P.md"), "# Plan\n\nThe gate is wooden.\n").unwrap();
    let (status, body) = w.set(
        json!({"set": "add_root", "path": format!("{here}/plan"), "name": "plan", "docs": true}),
    );
    assert_eq!(status, 200, "{body}");
    let config = w.config();
    assert!(config.starts_with("# my own remark"), "{config}");
    assert!(config.contains("# the code"), "{config}");
    let before = fs::read_to_string(w.dir.path().join("project.toml.before")).unwrap();
    assert_eq!(before, first);
    // the new directory can be searched at once
    let hits = w.get("find?q=wooden");
    assert_eq!(hits["hits"][0]["path"], "plan/P.md", "{hits}");
    // what makes no sense changes nothing
    for wrong in [
        json!({"set": "add_root", "path": format!("{here}/nothing"), "name": "x"}),
        json!({"set": "add_root", "path": "src", "name": "x"}),
        json!({"set": "add_root", "path": format!("{here}/plan"), "name": "plan"}),
        json!({"set": "skip_dirs", "value": ["a/b"]}),
        json!({"set": "server", "value": "yes"}),
        json!({"set": "auto_minutes", "name": "nothing", "value": 30}),
        json!({"set": "database", "value": "elsewhere.db"}),
    ] {
        assert_eq!(w.set(wrong.clone()).0, 422, "{wrong}");
        assert_eq!(w.config(), config, "{wrong}");
    }
    let (status, _) = w.set(
        json!({"set": "remove_root", "path": format!("{here}/plan"), "name": "plan", "docs": true}),
    );
    assert_eq!(status, 200);
    assert!(plan.join("P.md").exists());
    assert!(
        w.get("find?q=wooden")["hits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["path"] != "plan/P.md")
    );
}
