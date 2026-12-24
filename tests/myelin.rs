//! What one agent teaches, all of them know; and nothing is learned that nobody meant.
use std::fs;
use std::process::Command;
use tempfile::TempDir;

struct Project(TempDir);

impl Project {
    fn new(more: &str) -> Project {
        let t = tempfile::tempdir().unwrap();
        let here = t.path().to_string_lossy().replace('\\', "/");
        fs::create_dir_all(t.path().join("src")).unwrap();
        for (name, text) in [
            (
                "sac.rs",
                "/// Yakın kamerada saç titremesin diye bir yumuşatma\npub fn yumusat() {}\n",
            ),
            (
                "golge.rs",
                "/// Güneş gölgesi için kaskad hesabı\npub fn kaskad() {}\n",
            ),
            (
                "su.rs",
                "/// Su yüzeyi için dalga ile köpük\npub fn dalga() {}\n",
            ),
            (
                "kamera.rs",
                "/// Kamera oyuncuyu bir yay ile izler\npub fn izle() {}\n",
            ),
        ] {
            fs::write(t.path().join("src").join(name), text.repeat(3)).unwrap();
        }
        fs::write(
            t.path().join("p.toml"),
            format!("database='{here}/x.db'\n{more}[[root]]\npath='{here}/src'\nname='src'\n"),
        )
        .unwrap();
        Project(t)
    }

    fn run(&self, agent: &str, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_dubsar"))
            .arg("--config")
            .arg(self.0.path().join("p.toml"))
            .args(["--as", agent])
            .args(args)
            .env_remove("DUBSAR_AGENT")
            .current_dir(self.0.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn first(&self, agent: &str, question: &str) -> String {
        let answer = self.run(agent, &["ask", question, "--code"]);
        let line = answer.lines().find(|l| l.starts_with("  src/"));
        line.map_or(String::new(), |l| {
            l.trim().split(':').next().unwrap().to_string()
        })
    }
}

#[test]
fn a_meaning_taught_once_is_known_to_everybody() {
    let p = Project::new("");
    let answer = p.run("ada", &["ask", "hair flicker"]);
    assert!(answer.contains("no match"), "{answer}");
    assert!(answer.contains("missing: "), "{answer}");
    assert!(answer.contains("hair=?"), "{answer}");
    let answer = p.run(
        "ada",
        &[
            "ask",
            "hair flicker",
            "--means",
            "hair=saç, flicker=titremesin zıplama",
        ],
    );
    assert!(
        answer.contains("LEARNED for everybody: hair=sac, flicker=titremesin"),
        "{answer}"
    );
    assert!(answer.contains("never uses: ziplama"), "{answer}");
    assert!(answer.contains("  src/sac.rs"), "{answer}");
    // somebody else, in slightly other words, without teaching
    assert_eq!(p.first("ben", "flickering hair"), "src/sac.rs");
    assert!(p.run("ben", &["learned"]).contains("hair = sac"));
    p.run("ben", &["forget", "hair"]);
    assert!(!p.run("ben", &["learned"]).contains("hair"));
}

#[test]
fn a_question_leads_where_it_led_before() {
    let p = Project::new("");
    let question = "why does everything wobble outdoors";
    assert_eq!(p.first("ada", question), "");
    p.run("ada", &["show", "src/golge.rs"]);
    assert_eq!(p.first("ben", question), "src/golge.rs");
    assert_eq!(
        p.first("ben", "everything wobble outdoors again"),
        "src/golge.rs"
    );
    // one common word is not the same question
    assert_eq!(p.first("ben", "wobble of tables"), "");
    // asked in other words right before: both questions led here
    p.run("cem", &["ask", "foam sparkle ocean"]);
    p.run("cem", &["ask", "dalga köpük"]);
    p.run("cem", &["show", "dalga"]);
    assert_eq!(p.first("ben", "ocean foam sparkle"), "src/su.rs");
    // a path to a file that is gone leads nowhere
    fs::remove_file(p.0.path().join("src/golge.rs")).unwrap();
    assert_eq!(p.first("ben", question), "");
}

#[test]
fn a_wrong_habit_is_labelled_and_does_not_beat_the_words() {
    let p = Project::new("");
    // four agents ask the same and all open the wrong file
    for agent in ["ada", "ben", "cem", "deniz"] {
        p.run(agent, &["ask", "güneş gölgesi kaskad hesabı"]);
        p.run(agent, &["show", "src/su.rs"]);
    }
    let answer = p.run("eda", &["ask", "güneş gölgesi kaskad hesabı", "--code"]);
    let hits: Vec<&str> = answer.lines().filter(|l| l.starts_with("  src/")).collect();
    assert!(hits[0].starts_with("  src/golge.rs"), "{answer}");
    assert!(!hits[0].contains("LEARNED"), "{answer}");
    assert!(hits[1].starts_with("  src/su.rs"), "{answer}");
    assert!(hits[1].contains("led here 4 times"), "{answer}");
    // where the words say little, the path still leads
    let question = "everything wobbles near kaskad outdoors";
    for agent in ["ada", "ben"] {
        p.run(agent, &["ask", question]);
        p.run(agent, &["show", "src/su.rs"]);
    }
    assert_eq!(p.first("eda", question), "src/su.rs");
    assert!(
        p.run("eda", &["ask", question])
            .contains("led here 2 times")
    );
}

#[test]
fn nothing_is_learned_by_accident() {
    let p = Project::new("");
    // nobody knows who asked
    p.run("", &["ask", "purple elephants dancing"]);
    p.run("", &["show", "dalga"]);
    // somebody else opened something
    p.run("ada", &["ask", "green elephants sleeping"]);
    p.run("ben", &["show", "dalga"]);
    // opened first, asked later
    p.run("cem", &["show", "dalga"]);
    p.run("cem", &["ask", "yellow elephants singing"]);
    // the third file after a question has little to do with it
    p.run("deniz", &["ask", "yay kamera izler"]);
    for name in ["izle", "dalga", "kaskad"] {
        p.run("deniz", &["show", name]);
    }
    let learned = p.run("ada", &["learned"]);
    assert!(!learned.contains("elephants"), "{learned}");
    assert!(learned.contains("src/kamera.rs"), "{learned}");
    assert!(!learned.contains("src/golge.rs"), "{learned}");
}

#[test]
fn a_good_answer_is_not_questioned() {
    let p = Project::new("");
    for question in [
        "saç titremesin",
        "gölge kaskad",
        "dalga",
        "kamera oyuncuyu izler",
    ] {
        let answer = p.run("ada", &["ask", question]);
        assert!(!answer.contains("WEAK"), "{question}: {answer}");
    }
    // a slip of the finger
    let answer = p.run("ada", &["ask", "kaksad golegsi"]);
    assert!(answer.contains("almost the same: kaskad"), "{answer}");
}

#[test]
fn the_server_learns_too() {
    let p = Project::new("server=true\n");
    let question = "why does everything wobble outdoors";
    p.run("ada", &["status"]);
    let began = std::time::Instant::now();
    while !p.run("ada", &["status"]).contains("answered by the server") {
        assert!(began.elapsed().as_secs() < 20);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    p.run("ada", &["ask", question]);
    p.run("ada", &["show", "kaskad"]);
    // it is written down after the answer has gone out
    while p.first("ben", question) != "src/golge.rs" {
        assert!(began.elapsed().as_secs() < 30);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
