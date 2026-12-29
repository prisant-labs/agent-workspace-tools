//! The newer-content guard of `awt rollback`, through the real binary on the real filesystem:
//! the refusal, its exit code, and the way back that its message names.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const NEWER: &str = "{\"type\":\"user\",\"text\":\"written after the move\"}\n";

struct Fixture {
    root: tempfile::TempDir,
    home: tempfile::TempDir,
    src: String,
    dst: String,
}

fn show(out: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn append(path: &Path, text: &str) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes.extend_from_slice(text.as_bytes());
    std::fs::write(path, bytes).unwrap();
}

impl Fixture {
    /// A project with one conversation, already moved from `src` to `dst`.
    fn moved() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let src_dir = root.path().join("proj");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("f.txt"), b"x").unwrap();
        let fx = Fixture {
            src: src_dir.to_str().unwrap().to_string(),
            dst: root.path().join("moved").to_str().unwrap().to_string(),
            root,
            home,
        };
        let escaped = fx.src.replace('\\', "\\\\");
        std::fs::create_dir_all(fx.transcript(&fx.src).parent().unwrap()).unwrap();
        std::fs::write(
            fx.transcript(&fx.src),
            format!("{{\"cwd\":\"{escaped}\"}}\n"),
        )
        .unwrap();
        std::fs::write(
            fx.history(),
            format!("{{\"display\":\"one\",\"project\":\"{escaped}\"}}\n"),
        )
        .unwrap();
        let out = fx.apply("backup", &fx.src, &fx.dst);
        assert!(out.status.success(), "seed apply: {}", show(&out));
        fx
    }

    fn transcript(&self, project: &str) -> PathBuf {
        let encoded: String = project
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let projects = self.home.path().join(".claude").join("projects");
        projects.join(encoded).join("s.jsonl")
    }

    fn history(&self) -> PathBuf {
        self.home.path().join(".claude").join("history.jsonl")
    }

    fn awt(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_awt"))
            .args(["--home", self.home.path().to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    }

    fn apply(&self, backup: &str, src: &str, dst: &str) -> Output {
        let backup = self.root.path().join(backup);
        let backup = backup.to_str().unwrap();
        self.awt(&["--backup-root", backup, "apply", "--src", src, "--dst", dst])
    }

    fn manifest(&self) -> PathBuf {
        let mut runs = std::fs::read_dir(self.root.path().join("backup")).unwrap();
        runs.next().unwrap().unwrap().path().join("manifest.json")
    }

    fn rollback(&self) -> Output {
        self.awt(&["rollback", "--report", self.manifest().to_str().unwrap()])
    }
}

#[test]
fn a_refused_rollback_names_a_way_back_that_keeps_the_newer_message() {
    let fx = Fixture::moved();
    append(&fx.transcript(&fx.dst), NEWER);
    append(&fx.history(), NEWER);

    let out = fx.rollback();

    assert_eq!(out.status.code(), Some(2), "{}", show(&out));
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("s.jsonl"), "{stderr}");
    let advice = format!("awt apply --src \"{}\" --dst \"{}\"", fx.dst, fx.src);
    assert!(stderr.contains(&advice), "{stderr}");
    assert!(Path::new(&fx.dst).join("f.txt").exists(), "nothing moved");
    assert!(!Path::new(&fx.src).exists(), "nothing moved");

    // Follow the advice.
    let out = fx.apply("backup-2", &fx.dst, &fx.src);
    assert!(out.status.success(), "move back: {}", show(&out));
    assert!(Path::new(&fx.src).join("f.txt").exists());
    let escaped = fx.src.replace('\\', "\\\\");
    assert_eq!(
        std::fs::read_to_string(fx.transcript(&fx.src)).unwrap(),
        format!("{{\"cwd\":\"{escaped}\"}}\n{NEWER}")
    );
    assert_eq!(
        std::fs::read_to_string(fx.history()).unwrap(),
        format!("{{\"display\":\"one\",\"project\":\"{escaped}\"}}\n{NEWER}")
    );
}

/// The project is back already, so the message must not advise to move it back.
#[test]
fn a_repeated_rollback_does_not_advise_a_move() {
    let fx = Fixture::moved();
    let out = fx.rollback();
    assert!(out.status.success(), "{}", show(&out));
    append(&fx.transcript(&fx.src), NEWER);

    let out = fx.rollback();

    assert_eq!(out.status.code(), Some(2), "{}", show(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("awt apply"), "{stderr}");
    assert!(stderr.contains("before the run are in"), "{stderr}");
}

#[test]
fn a_backup_from_an_older_build_says_where_the_copies_are() {
    let fx = Fixture::moved();
    let manifest = fx.manifest();
    let mut m: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    for e in m["entries"].as_array_mut().unwrap() {
        e.as_object_mut().unwrap().remove("after");
    }
    std::fs::write(&manifest, m.to_string()).unwrap();
    append(&fx.transcript(&fx.dst), NEWER);

    let out = fx.rollback();

    assert!(out.status.success(), "{}", show(&out));
    let copies = manifest.with_file_name("before-rollback");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains(copies.to_str().unwrap()), "{stderr}");
    let kept = std::fs::read_dir(&copies)
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .any(|text| text.ends_with(NEWER));
    assert!(kept, "the newer message must survive in {copies:?}");
}
