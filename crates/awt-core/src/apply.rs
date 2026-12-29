use crate::backup::{record_after, snapshot, Expected};
use crate::error::{AwtError, Result};
use crate::fs::FileSystem;
use crate::model::{Applied, Change};
use crate::plan::Plan;
use crate::report::Report;
use crate::rewrite::anchored_rewrite;
use std::path::Path;

pub struct ApplyOpts {
    pub run_id: String,
    pub auto_rollback: bool,
    pub force: bool,
}

pub fn apply(plan: &Plan, fs: &dyn FileSystem, backup_root: &Path, run_id: &str) -> Result<Report> {
    let manifest = snapshot(plan, fs, backup_root, run_id)?;
    let mut expected_state = Expected::new(&manifest);
    // Re-check after the snapshot and before the first change. A destination that appeared since
    // `plan` is not ours, so failing at its rename would leave rollback unable to tell that
    // folder from one this run put there. Refusing here means there is nothing to undo.
    if let Some(conflict) = crate::plan::rename_conflict(fs, &plan.changes) {
        return Err(AwtError::DestinationExists(format!(
            "{conflict}. This appeared after plan, and nothing was changed"
        )));
    }
    for c in &plan.changes {
        if let Change::MergeDir { from, to } = c {
            if let Some(conflict) = crate::plan::merge_conflict(fs, from, to)? {
                return Err(AwtError::DestinationExists(format!(
                    "{conflict}. This appeared after plan, and nothing was changed"
                )));
            }
        }
    }
    let mut applied = Vec::new();

    // 1. rename dirs first (so post-rename RewriteFile paths resolve), except MoveTree.
    //    MergeDir is handled here too (before pass-2 rewrites the moved *.jsonl in place).
    for c in &plan.changes {
        match c {
            Change::RenameDir { from, to } => {
                if fs.exists(from) {
                    fs.rename(from, to)?;
                }
                applied.push(Applied {
                    change: format!("rename {} -> {}", from.display(), to.display()),
                    counts: 0,
                });
            }
            Change::MergeDir { from, to } => {
                // Move every file under `from` into the existing `to`, preserving relative
                // sub-paths. Refuse to overwrite any file B already has (never clobber B's
                // history) - session filenames are UUIDs so this should never fire, but if it
                // does we stop loudly rather than lose data. Then remove the now-empty `from`.
                let mut moved = 0usize;
                for file in crate::fs::walk_files_strict(fs, from)? {
                    let rel = file.strip_prefix(from).map_err(|e| {
                        AwtError::VerifyFailed(format!(
                            "merge: {} not under {}: {e}",
                            file.display(),
                            from.display()
                        ))
                    })?;
                    let dest = to.join(rel);
                    if fs.exists(&dest) {
                        return Err(AwtError::VerifyFailed(format!(
                            "merge collision: {} exists",
                            dest.display()
                        )));
                    }
                    if let Some(parent) = dest.parent() {
                        fs.create_dir_all(parent)?;
                    }
                    fs.rename(&file, &dest)?;
                    moved += 1;
                }
                if fs.exists(from) {
                    fs.remove_dir_all(from)?;
                }
                applied.push(Applied {
                    change: format!("merge {} -> {}", from.display(), to.display()),
                    counts: moved,
                });
            }
            _ => {}
        }
    }
    // 2. rewrites and json edits
    for c in &plan.changes {
        match c {
            Change::RewriteFile {
                path,
                rules,
                expected,
            } => {
                let bytes = fs.read(path)?;
                let text = std::str::from_utf8(&bytes).map_err(|e| {
                    AwtError::UnrecognizedFormat(format!("{}: {e}", path.display()))
                })?;
                let (out, n) = anchored_rewrite(text, rules);
                if n != *expected {
                    return Err(AwtError::VerifyFailed(format!(
                        "{}: expected {expected} edits, live count {n}",
                        path.display()
                    )));
                }
                fs.write(path, out.as_bytes())?;
                expected_state.rewrote(path, &bytes, out.as_bytes());
                applied.push(Applied {
                    change: format!("rewrite {}", path.display()),
                    counts: n,
                });
            }
            Change::RenameJsonKey {
                path,
                from,
                to,
                expected,
            }
            | Change::RewriteJsonArrayValue {
                path,
                from,
                to,
                expected,
            } => {
                let bytes = fs.read(path)?;
                let text = std::str::from_utf8(&bytes).map_err(|e| {
                    AwtError::UnrecognizedFormat(format!("{}: {e}", path.display()))
                })?;
                let n = text.matches(from.as_str()).count();
                if n != *expected {
                    return Err(AwtError::VerifyFailed(format!(
                        "{}: expected {expected}, live {n}",
                        path.display()
                    )));
                }
                let out = text.replace(from.as_str(), to.as_str());
                fs.write(path, out.as_bytes())?;
                expected_state.rewrote(path, &bytes, out.as_bytes());
                applied.push(Applied {
                    change: format!("json {}", path.display()),
                    counts: n,
                });
            }
            _ => {}
        }
    }
    // 3. move tree LAST
    for c in &plan.changes {
        if let Change::MoveTree { from, to } = c {
            // A missing source here is fatal, never a skip (AC-55). The plan guaranteed the
            // source existed at plan time; if it vanished since (concurrent delete, ejected
            // volume), recording the move as applied would be a false success on the user's
            // most trust-sensitive claim. Failing returns Err, which apply_verified turns
            // into an auto-rollback of the store rewrites already made above.
            if !fs.exists(from) {
                return Err(AwtError::SourceMissing(format!(
                    "{} vanished between plan and apply",
                    from.display()
                )));
            }
            fs.rename(from, to)?;
            applied.push(Applied {
                change: format!("move {} -> {}", from.display(), to.display()),
                counts: 0,
            });
        }
    }
    // 4. Record how this run left each file, so that rollback can tell its work from newer content.
    let backup_dir = backup_root.join(format!("awt-{run_id}"));
    record_after(fs, &backup_dir, manifest, &expected_state)?;
    Ok(Report {
        run_id: run_id.to_string(),
        applied,
        backup_dir: format!("awt-{run_id}"),
        verify: None,
        warnings: plan.warnings.clone(),
    })
}

/// Where to find what an automatic rollback replaced, if it replaced anything it did not know.
fn copies_note(manifest: &Path, kept: &[std::path::PathBuf]) -> String {
    if kept.is_empty() {
        return String::new();
    }
    let dir = manifest.with_file_name("before-rollback");
    format!("; the files it replaced are kept in {}", dir.display())
}

/// Roll back after a failed verification, and say what actually happened. The move did complete
/// here, so a refused rollback leaves it in place, whatever the refusal's own message says.
fn undo_after_failed_verify(manifest: &Path, fs: &dyn FileSystem, opts: &ApplyOpts) -> String {
    if !opts.auto_rollback {
        return "; automatic rollback is off, so the move is still in place".to_string();
    }
    match crate::rollback::undo_own_run(manifest, fs) {
        Ok(kept) => format!(
            "; the apply was rolled back{}",
            copies_note(manifest, &kept)
        ),
        Err(refused) => format!(
            "; automatic rollback did not complete ({refused}), so the move is still in place: \
             resolve that, then run awt rollback on this backup"
        ),
    }
}

pub fn apply_verified(
    plan: &Plan,
    fs: &dyn FileSystem,
    backup_root: &Path,
    opts: &ApplyOpts,
) -> Result<Report> {
    let backup_dir = backup_root.join(format!("awt-{}", opts.run_id));
    let manifest_path = backup_dir.join("manifest.json");
    let mut report = match apply(plan, fs, backup_root, &opts.run_id) {
        Ok(r) => r,
        // The re-check refused before the first change, so there is nothing to undo. A rollback
        // here would rewrite every backed-up file, and a live session may have appended to one
        // since the snapshot.
        Err(e @ AwtError::DestinationExists(_)) => return Err(e),
        Err(e) => {
            // A refused rollback leaves the move half-applied, so it must not be swallowed. No
            // manifest means the snapshot itself failed, and nothing has changed.
            let mut rollback_outcome = String::new();
            if opts.auto_rollback && fs.exists(&manifest_path) {
                rollback_outcome = match crate::rollback::undo_own_run(&manifest_path, fs) {
                    Ok(kept) => copies_note(&manifest_path, &kept),
                    Err(refused) => format!(
                        "; automatic rollback did not complete ({refused}), so the move may be \
                         half-applied: resolve that, then run awt rollback on this backup"
                    ),
                };
            }
            return Err(AwtError::VerifyFailed(format!(
                "apply failed ({e:?}){rollback_outcome}; backup at {}",
                backup_dir.display()
            )));
        }
    };
    let manifest = crate::backup::Manifest::load(fs, &manifest_path)?;
    // A verify that ERRORS is treated exactly like a verify that fails (AC-59): the apply's
    // postconditions are unproven either way, and an unproven migration must not stand. The
    // previous `?` here bubbled the error up PAST the rollback branch, stranding the move in
    // a "done but unverifiable" state.
    let results = match crate::verify::verify(fs, &plan.home, &plan.mv, Some(&manifest), Some(plan))
    {
        Ok(r) => r,
        Err(e) => {
            return Err(AwtError::VerifyFailed(format!(
                "verification could not run ({e}){}; backup at {}",
                undo_after_failed_verify(&manifest_path, fs, opts),
                backup_dir.display()
            )));
        }
    };
    let failed: Vec<_> = results.iter().filter(|r| !r.ok).collect();
    if !failed.is_empty() {
        let names: Vec<&str> = failed.iter().map(|r| r.check.as_str()).collect();
        return Err(AwtError::VerifyFailed(format!(
            "{} checks failed ({}){}; backup at {}",
            failed.len(),
            names.join(", "),
            undo_after_failed_verify(&manifest_path, fs, opts),
            backup_dir.display()
        )));
    }
    report.verify = Some(results);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AwtError;
    use crate::fs::{FileSystem, MemoryFileSystem};
    use crate::model::{Change, Move};
    use crate::plan::{build_plan, PlanOpts};
    use std::path::Path;

    #[test]
    fn apply_rewrites_cwd_and_moves_folder_last() {
        let fs = MemoryFileSystem::new();
        fs.write(
            Path::new("/h/.claude/projects/E--Projects-A/s.jsonl"),
            b"{\"cwd\":\"E:\\\\Projects\\\\A\"}\n",
        )
        .unwrap();
        fs.write(Path::new("E:/Projects/A/f.txt"), b"x").unwrap();
        let mv = Move {
            src_abs: "E:\\Projects\\A".into(),
            dst_abs: "E:\\Projects\\B".into(),
        };
        let opts = PlanOpts {
            force: false,
            move_folder: true,
        };
        let plan = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap();
        apply(&plan, &fs, Path::new("/backup"), "T").unwrap();
        let moved = fs
            .read(Path::new("/h/.claude/projects/E--Projects-B/s.jsonl"))
            .unwrap();
        assert!(String::from_utf8_lossy(&moved).contains("E:\\\\Projects\\\\B"));
        assert!(fs.exists(Path::new("E:/Projects/B/f.txt")));
        assert!(!fs.exists(Path::new("E:/Projects/A/f.txt")));
    }

    #[test]
    fn apply_verified_rolls_back_on_failure() {
        let fs = MemoryFileSystem::new();
        let orig = b"{\"cwd\":\"E:\\\\Projects\\\\A\"}\n";
        fs.write(Path::new("/h/.claude/projects/E--Projects-A/s.jsonl"), orig)
            .unwrap();
        fs.write(Path::new("E:/Projects/A/f.txt"), b"x").unwrap();
        let mv = Move {
            src_abs: "E:\\Projects\\A".into(),
            dst_abs: "E:\\Projects\\B".into(),
        };
        let opts = PlanOpts {
            force: false,
            move_folder: true,
        };
        let mut plan = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap();
        // Inject an impossible expected count so apply's count-guard trips mid-apply (after the
        // dir rename, before the folder move), forcing apply_verified onto its rollback path.
        let mut injected = false;
        for c in &mut plan.changes {
            if let Change::RewriteFile { expected, .. } = c {
                *expected += 999;
                injected = true;
            }
        }
        assert!(injected, "fixture must produce a RewriteFile to corrupt");
        let aopts = ApplyOpts {
            run_id: "T".into(),
            auto_rollback: true,
            force: false,
        };
        let err = apply_verified(&plan, &fs, Path::new("/backup"), &aopts).unwrap_err();
        assert!(matches!(err, AwtError::VerifyFailed(_)), "{err:?}");
        // pre-move state restored: source folder intact, dest absent, old transcript byte-restored
        assert!(fs.exists(Path::new("E:/Projects/A/f.txt")));
        assert!(!fs.exists(Path::new("E:/Projects/B/f.txt")));
        assert_eq!(
            fs.read(Path::new("/h/.claude/projects/E--Projects-A/s.jsonl"))
                .unwrap(),
            orig
        );
    }

    #[test]
    fn second_apply_is_noop() {
        let fs = MemoryFileSystem::new();
        fs.write(
            Path::new("/h/.claude/projects/E--Projects-A/s.jsonl"),
            b"{\"cwd\":\"E:\\\\Projects\\\\A\"}\n",
        )
        .unwrap();
        fs.write(Path::new("E:/Projects/A/f.txt"), b"x").unwrap();
        let mv = Move {
            src_abs: "E:\\Projects\\A".into(),
            dst_abs: "E:\\Projects\\B".into(),
        };
        let opts = PlanOpts {
            force: false,
            move_folder: true,
        };
        let plan = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap();
        let aopts = ApplyOpts {
            run_id: "T".into(),
            auto_rollback: true,
            force: false,
        };
        apply_verified(&plan, &fs, Path::new("/backup"), &aopts).unwrap();
        // After a completed move the dest folder exists, so re-planning trips the guard:
        // that DestinationExists is the v1 idempotency signal.
        let err = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap_err();
        assert!(
            matches!(err, crate::error::AwtError::DestinationExists(_)),
            "{err:?}"
        );
    }

    #[test]
    fn corrupt_claude_json_hard_fails_before_writing() {
        let fs = MemoryFileSystem::new();
        fs.write(Path::new("/h/.claude.json"), b"{ not json")
            .unwrap();
        fs.write(
            Path::new("/h/.claude/projects/E--Projects-A/s.jsonl"),
            b"{\"cwd\":\"E:\\\\Projects\\\\A\"}\n",
        )
        .unwrap();
        fs.write(Path::new("E:/Projects/A/f.txt"), b"x").unwrap();
        let mv = Move {
            src_abs: "E:\\Projects\\A".into(),
            dst_abs: "E:\\Projects\\B".into(),
        };
        let opts = PlanOpts {
            force: false,
            move_folder: true,
        };
        let err = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap_err();
        assert!(matches!(err, AwtError::UnrecognizedFormat(_)));
        assert!(!fs.exists(Path::new("E:/Projects/B/f.txt"))); // nothing moved
    }
}
