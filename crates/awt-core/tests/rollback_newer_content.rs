//! Rollback used to write the pre-move bytes over whatever was there. A message added to a moved
//! conversation was lost, with exit 0 and no copy.
//!
//! Contract under test: `apply` records how it left each file. Rollback refuses, before any
//! change, when a file is neither as the run found it nor as the run left it. Without that record
//! (an older manifest, or an apply that failed midway) it cannot tell, so it keeps a copy of every
//! file it replaces.

use awt_core::apply::{apply, apply_verified, ApplyOpts};
use awt_core::error::AwtError;
use awt_core::fs::{FileSystem, MemoryFileSystem};
use awt_core::model::{Change, Move};
use awt_core::plan::{build_plan, Plan, PlanOpts};
use awt_core::repair::{apply_repair, build_repair_plan};
use awt_core::rollback::{rollback, verify_rollback};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MANIFEST: &str = "/backup/awt-T/manifest.json";
const TRANSCRIPT: &[u8] = b"{\"cwd\":\"E:\\\\Projects\\\\A\"}\n";
const HISTORY: &[u8] = b"{\"display\":\"one\",\"project\":\"E:\\\\Projects\\\\A\"}\n";
const CLAUDE_JSON: &[u8] = b"{\"projects\":{\"E:/Projects/A\":{}}}";
const NEWER: &[u8] = b"{\"cwd\":\"E:\\\\Projects\\\\B\",\"text\":\"written after the move\"}\n";

fn write(fs: &MemoryFileSystem, path: &str, data: &[u8]) {
    fs.write(Path::new(path), data).unwrap();
}

fn read(fs: &MemoryFileSystem, path: &str) -> Vec<u8> {
    fs.read(Path::new(path)).unwrap()
}

fn append(fs: &MemoryFileSystem, path: &str, data: &[u8]) {
    let mut bytes = read(fs, path);
    bytes.extend_from_slice(data);
    write(fs, path, &bytes);
}

fn state_hash(path: &str) -> String {
    let digest = Sha256::digest(path.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn plugin_state(name: &str) -> String {
    format!(
        "/h/.claude/plugins/data/codex/state/{name}-{}/state.json",
        state_hash(&format!("E:\\Projects\\{name}"))
    )
}

fn seed() -> MemoryFileSystem {
    let fs = MemoryFileSystem::new();
    write(&fs, "/h/.claude/projects/E--Projects-A/s.jsonl", TRANSCRIPT);
    write(
        &fs,
        "/h/.claude/projects/E--Projects-A/memory/MEMORY.md",
        b"# notes\n",
    );
    write(&fs, "/h/.claude/history.jsonl", HISTORY);
    write(&fs, "/h/.claude.json", CLAUDE_JSON);
    write(&fs, &plugin_state("A"), b"{\"n\":1}");
    write(&fs, "E:/Projects/A/f.txt", b"x");
    fs
}

fn plan(fs: &MemoryFileSystem, move_folder: bool) -> Plan {
    let mv = Move {
        src_abs: r"E:\Projects\A".into(),
        dst_abs: r"E:\Projects\B".into(),
    };
    let opts = PlanOpts {
        force: false,
        move_folder,
    };
    build_plan(fs, Path::new("/h"), &mv, &opts).unwrap()
}

fn moved() -> MemoryFileSystem {
    let fs = seed();
    apply(&plan(&fs, true), &fs, Path::new("/backup"), "T").unwrap();
    fs
}

/// Every file with its bytes, so "nothing was changed" covers the whole filesystem.
fn everything(fs: &MemoryFileSystem) -> BTreeMap<PathBuf, Vec<u8>> {
    ["/h", "/backup", "E:/Projects"]
        .iter()
        .flat_map(|root| awt_core::fs::walk_files(fs, Path::new(root)))
        .map(|p| {
            let bytes = fs.read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

fn assert_refuses_untouched(fs: &MemoryFileSystem, changed_file: &str) {
    let before = everything(fs);
    let err = rollback(Path::new(MANIFEST), fs).expect_err("newer content must refuse");
    match &err {
        AwtError::Locked(msg) => assert!(msg.contains(changed_file), "must name the file: {msg}"),
        other => panic!("expected a guard refusal (exit 2), got {other:?}"),
    }
    assert_eq!(everything(fs), before, "a refusal must change nothing");
}

/// The files that rollback set aside, by content.
fn kept_copies(fs: &MemoryFileSystem) -> Vec<Vec<u8>> {
    awt_core::fs::walk_files(fs, Path::new("/backup/awt-T/before-rollback"))
        .iter()
        .map(|p| fs.read(p).unwrap())
        .collect()
}

/// A manifest as an older build wrote it: no record of how the run left each file.
fn strip_after(fs: &MemoryFileSystem) {
    let mut m: serde_json::Value = serde_json::from_slice(&read(fs, MANIFEST)).unwrap();
    let mut stripped = 0;
    for e in m["entries"].as_array_mut().unwrap() {
        if e.as_object_mut().unwrap().remove("after").is_some() {
            stripped += 1;
        }
    }
    assert!(stripped > 0, "precondition: apply records `after`");
    write(fs, MANIFEST, m.to_string().as_bytes());
}

#[test]
fn a_newer_message_in_a_moved_conversation_refuses() {
    let fs = moved();
    append(&fs, "/h/.claude/projects/E--Projects-B/s.jsonl", NEWER);
    assert_refuses_untouched(&fs, "s.jsonl");
}

/// A sidecar is never rewritten by the move, but the restore step writes it back all the same.
#[test]
fn a_newer_sidecar_in_a_moved_conversation_folder_refuses() {
    let fs = moved();
    append(
        &fs,
        "/h/.claude/projects/E--Projects-B/memory/MEMORY.md",
        b"- newer\n",
    );
    assert_refuses_untouched(&fs, "MEMORY.md");
}

#[test]
fn a_newer_line_in_the_shared_history_refuses() {
    let fs = moved();
    append(&fs, "/h/.claude/history.jsonl", NEWER);
    assert_refuses_untouched(&fs, "history.jsonl");
}

#[test]
fn a_newer_setting_in_claude_json_refuses() {
    let fs = moved();
    write(
        &fs,
        "/h/.claude.json",
        b"{\"n\":2,\"projects\":{\"E:/Projects/B\":{}}}",
    );
    assert_refuses_untouched(&fs, ".claude.json");
}

/// A plugin-state folder is named by a hash, so its new place comes from the recorded `to`.
#[test]
fn newer_plugin_state_refuses() {
    let fs = moved();
    assert!(
        fs.exists(Path::new(&plugin_state("B"))),
        "precondition: moved"
    );
    write(&fs, &plugin_state("B"), b"{\"n\":2}");
    assert_refuses_untouched(&fs, "state.json");
}

/// `associate` into a project with its own history moves the files into that project's folder.
/// The un-merge step deleted a conversation continued there.
#[test]
fn a_newer_message_in_a_merged_conversation_refuses() {
    let fs = seed();
    write(
        &fs,
        "/h/.claude/projects/E--Projects-B/b.jsonl",
        b"{\"cwd\":\"E:\\\\Projects\\\\B\"}\n",
    );
    fs.remove_dir_all(Path::new("E:/Projects/A")).unwrap();
    write(&fs, "E:/Projects/B/f.txt", b"x");
    let plan = plan(&fs, false);
    assert!(
        plan.changes
            .iter()
            .any(|c| matches!(c, Change::MergeDir { .. })),
        "precondition: this must be a merge"
    );
    apply(&plan, &fs, Path::new("/backup"), "T").unwrap();
    append(&fs, "/h/.claude/projects/E--Projects-B/s.jsonl", NEWER);
    assert_refuses_untouched(&fs, "s.jsonl");
}

/// `repair` writes through the same path, and its undo has the same duty.
#[test]
fn a_newer_line_after_a_repair_refuses() {
    let fs = MemoryFileSystem::new();
    write(
        &fs,
        "/h/.claude/history.jsonl",
        b"{\"project\":\"::\\\\Projects\\\\A\"}\n",
    );
    write(&fs, "E:/Projects/A/f.txt", b"x");
    let plan = build_repair_plan(&fs, Path::new("/h")).unwrap();
    assert!(plan.change.is_some(), "precondition: there is a repair");
    apply_repair(&plan, &fs, Path::new("/backup"), "T").unwrap();
    append(&fs, "/h/.claude/history.jsonl", NEWER);
    assert_refuses_untouched(&fs, "history.jsonl");
}

/// Running the same rollback again, after work went on in the restored project, is the same loss.
#[test]
fn a_second_rollback_after_newer_work_refuses() {
    let fs = moved();
    rollback(Path::new(MANIFEST), &fs).unwrap();
    append(&fs, "/h/.claude/projects/E--Projects-A/s.jsonl", NEWER);
    assert_refuses_untouched(&fs, "s.jsonl");
}

/// Files that the move did not know are not restored over, so they must not block the undo.
#[test]
fn a_new_conversation_and_new_project_files_do_not_block_and_survive() {
    let fs = moved();
    write(&fs, "/h/.claude/projects/E--Projects-B/new.jsonl", NEWER);
    write(&fs, "E:/Projects/B/new.txt", b"new");

    let kept = rollback(Path::new(MANIFEST), &fs).unwrap();

    assert!(kept.is_empty(), "nothing newer was replaced: {kept:?}");
    assert_eq!(
        read(&fs, "/h/.claude/projects/E--Projects-A/new.jsonl"),
        NEWER
    );
    assert_eq!(read(&fs, "E:/Projects/A/new.txt"), b"new");
    assert_eq!(
        read(&fs, "/h/.claude/projects/E--Projects-A/s.jsonl"),
        TRANSCRIPT
    );
    let results = verify_rollback(Path::new(MANIFEST), &fs).unwrap();
    assert!(results.iter().all(|r| r.ok), "{results:?}");
}

/// Claude Code deletes old conversations. A file that is gone holds nothing newer.
#[test]
fn a_file_deleted_since_the_move_does_not_block() {
    let fs = moved();
    fs.remove_file(Path::new("/h/.claude/projects/E--Projects-B/s.jsonl"))
        .unwrap();
    rollback(Path::new(MANIFEST), &fs).unwrap();
    assert_eq!(
        read(&fs, "/h/.claude/projects/E--Projects-A/s.jsonl"),
        TRANSCRIPT
    );
}

#[test]
fn an_older_manifest_still_rolls_back_and_keeps_the_newer_bytes() {
    let fs = moved();
    strip_after(&fs);
    append(&fs, "/h/.claude/projects/E--Projects-B/s.jsonl", NEWER);
    let newer = read(&fs, "/h/.claude/projects/E--Projects-B/s.jsonl");

    let kept = rollback(Path::new(MANIFEST), &fs).unwrap();

    assert!(!kept.is_empty(), "the caller must be told about the copies");
    assert_eq!(
        read(&fs, "/h/.claude/projects/E--Projects-A/s.jsonl"),
        TRANSCRIPT
    );
    assert!(
        kept_copies(&fs).contains(&newer),
        "the replaced bytes must survive in the backup folder"
    );

    // Rolling back again must not overwrite the copies of the first time.
    append(&fs, "/h/.claude/projects/E--Projects-A/s.jsonl", b"{}\n");
    let newest = read(&fs, "/h/.claude/projects/E--Projects-A/s.jsonl");
    rollback(Path::new(MANIFEST), &fs).unwrap();
    let copies = kept_copies(&fs);
    assert!(copies.contains(&newer) && copies.contains(&newest));
}

/// A filesystem where a session adds a line to the moved conversation, right after the rename to
/// a path with this ending.
struct SessionWritesDuringApply(MemoryFileSystem, &'static str, &'static [u8]);

impl FileSystem for SessionWritesDuringApply {
    fn read(&self, p: &Path) -> std::io::Result<Vec<u8>> {
        self.0.read(p)
    }
    fn write(&self, p: &Path, d: &[u8]) -> std::io::Result<()> {
        self.0.write(p, d)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.0.rename(from, to)?;
        if to.ends_with(self.1) {
            append(&self.0, "/h/.claude/projects/E--Projects-B/s.jsonl", self.2);
        }
        Ok(())
    }
    fn exists(&self, p: &Path) -> bool {
        self.0.exists(p)
    }
    fn is_file(&self, p: &Path) -> bool {
        self.0.is_file(p)
    }
    fn is_dir(&self, p: &Path) -> bool {
        self.0.is_dir(p)
    }
    fn read_dir(&self, p: &Path) -> std::io::Result<Vec<PathBuf>> {
        self.0.read_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> std::io::Result<()> {
        self.0.create_dir_all(p)
    }
    fn copy(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.0.copy(from, to)
    }
    fn remove_file(&self, p: &Path) -> std::io::Result<()> {
        self.0.remove_file(p)
    }
    fn remove_dir_all(&self, p: &Path) -> std::io::Result<()> {
        self.0.remove_dir_all(p)
    }
    fn mtime_secs(&self, p: &Path) -> std::io::Result<u64> {
        self.0.mtime_secs(p)
    }
}

/// The run rewrites the longer file, so what it left is not what the snapshot can restore. It
/// must not be recorded as a state that is safe to replace.
#[test]
fn a_message_that_arrives_during_apply_is_not_recorded_as_ours() {
    let fs = SessionWritesDuringApply(seed(), "E--Projects-B", b"{}\n");
    apply(&plan(&fs.0, true), &fs, Path::new("/backup"), "T").unwrap();
    assert_refuses_untouched(&fs.0, "s.jsonl");
}

/// A session that still names the old path makes the verification fail, and the file is newer at
/// the same time. An unproven move must not stay (AC-59), so this undo must not refuse.
#[test]
fn a_failed_verification_rolls_back_and_keeps_the_newer_bytes() {
    let fs = SessionWritesDuringApply(seed(), "Projects/B", TRANSCRIPT);
    let opts = ApplyOpts {
        run_id: "T".into(),
        auto_rollback: true,
        force: false,
    };

    let err = apply_verified(&plan(&fs.0, true), &fs, Path::new("/backup"), &opts).unwrap_err();

    let text = err.to_string();
    assert!(text.contains("the apply was rolled back"), "{text}");
    assert!(text.contains("before-rollback"), "{text}");
    assert!(fs.exists(Path::new("E:/Projects/A/f.txt")));
    assert_eq!(
        read(&fs.0, "/h/.claude/projects/E--Projects-A/s.jsonl"),
        TRANSCRIPT
    );
    let moved_line = b"{\"cwd\":\"E:\\\\Projects\\\\B\"}\n";
    let newer = [moved_line.as_slice(), TRANSCRIPT].concat();
    assert_eq!(kept_copies(&fs.0), vec![newer]);
}

/// An apply that fails midway has no record. It must still undo itself.
#[test]
fn a_failed_apply_still_rolls_back_by_itself() {
    let fs = seed();
    let mut plan = plan(&fs, true);
    let last = plan
        .changes
        .iter_mut()
        .rev()
        .find_map(|c| match c {
            Change::RewriteFile { expected, .. } => Some(expected),
            _ => None,
        })
        .expect("the plan rewrites a file");
    *last += 999;
    let opts = ApplyOpts {
        run_id: "T".into(),
        auto_rollback: true,
        force: false,
    };

    let err = apply_verified(&plan, &fs, Path::new("/backup"), &opts).unwrap_err();

    let text = err.to_string();
    assert!(!text.contains("did not complete"), "{text}");
    assert!(text.contains("before-rollback"), "{text}");
    assert_eq!(
        read(&fs, "/h/.claude/projects/E--Projects-A/s.jsonl"),
        TRANSCRIPT
    );
    assert_eq!(read(&fs, "/h/.claude/history.jsonl"), HISTORY);
    assert_eq!(read(&fs, "/h/.claude.json"), CLAUDE_JSON);
}
