use crate::backup::{hexd, Manifest};
use crate::error::{AwtError, Result};
use crate::fs::FileSystem;
use crate::model::VerifyResult;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Where a `<dir-rename>` entry's directory went (F-1).
///
/// The manifest records this. A manifest written before it did has no `to`, so the destination
/// is rebuilt from the same two naming rules that planned the rename. Those manifests are the
/// recovery path for moves already made, so they must keep working. The rule is chosen by where
/// the folder lives, not by searching its name for `encode(src)`: a plugin-state folder is named
/// by a hash, and a transcript folder's stored spelling need not equal `encode(src)`.
pub(crate) fn rename_destination(original: &str, recorded: Option<&str>, dst_abs: &str) -> PathBuf {
    if let Some(to) = recorded {
        return PathBuf::from(to);
    }
    let old = Path::new(original);
    let parent = old.parent().unwrap_or(old);
    let name = if parent.ends_with("projects") {
        crate::paths::encode_project_dir(dst_abs)
    } else {
        crate::stores::plugin_state::state_dir_name(dst_abs)
    };
    parent.join(name)
}

/// The folder that a `<merge-dir>` entry's files went into: the sibling of the old folder that is
/// named for the destination.
pub(crate) fn merge_destination(original: &str, dst_abs: &str) -> PathBuf {
    let from = original.replace('\\', "/");
    let name = crate::paths::encode_project_dir(dst_abs);
    match Path::new(&from).parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

/// What a rollback does with a file that is known to be newer than the run.
#[derive(Clone, Copy, PartialEq)]
enum Newer {
    /// A person asked for the undo and can choose another way back.
    Refuse,
    /// The run is undoing itself. A half-applied or unproven move must not stay (AC-59), so go
    /// ahead and keep a copy.
    KeepCopy,
}

/// Protect content that is newer than the run, before the first change of a rollback.
///
/// A file that is neither as the run found it nor as the run left it holds something the backup
/// does not have, and restoring over it would lose that. A manifest with no record of how the run
/// left its files gives no way to tell. That covers manifests of older builds and an apply that
/// failed midway, and both must still roll back. So every file that is about to be replaced is
/// copied into the backup folder first. Returns those copies.
fn protect_newer_content(
    m: &Manifest,
    manifest_path: &Path,
    fs: &dyn FileSystem,
    on_newer: Newer,
) -> Result<Vec<PathBuf>> {
    let mut newer: Vec<String> = Vec::new();
    let mut to_copy: Vec<PathBuf> = Vec::new();
    for e in m.entries.iter().filter(|e| !e.sha256.is_empty()) {
        // After an earlier rollback the file is back at its original path, so look there too.
        let original = PathBuf::from(&e.original);
        let applied = m.applied_path(&e.original);
        let mut places = vec![applied];
        if places[0] != original {
            places.push(original);
        }
        for place in places {
            if !fs.is_file(&place) {
                continue;
            }
            let hash = hexd(&fs.read(&place)?);
            if hash == e.sha256 || e.after.as_ref() == Some(&hash) {
                continue;
            }
            // One file can have several entries, one for each kind of edit.
            if e.after.is_none() || on_newer == Newer::KeepCopy {
                if !to_copy.contains(&place) {
                    to_copy.push(place);
                }
            } else if !newer.contains(&place.display().to_string()) {
                newer.push(place.display().to_string());
            }
        }
    }
    if !newer.is_empty() {
        let shown = newer.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        let more = match newer.len().saturating_sub(5) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        let moved_folder = m.entries.iter().any(|e| e.backup.starts_with("<move-tree"));
        // After an earlier rollback the project is back already.
        let still_moved = moved_folder
            && fs.exists(Path::new(&m.mv.dst_abs))
            && !fs.exists(Path::new(&m.mv.src_abs));
        let next = if still_moved {
            format!(
                "To go back and keep the newer content, move the project back instead: awt apply \
                 --src \"{}\" --dst \"{}\"",
                m.mv.dst_abs, m.mv.src_abs
            )
        } else {
            format!(
                "The files as they were before the run are in {}",
                manifest_path.parent().unwrap_or(manifest_path).display()
            )
        };
        return Err(AwtError::Locked(format!(
            "rollback refused: {} file(s) changed since the run, and restoring them would delete \
             what is newer: {shown}{more}. Nothing was changed. {next}",
            newer.len()
        )));
    }
    let dir = manifest_path.with_file_name("before-rollback");
    let mut kept = Vec::new();
    let mut n = 0;
    for place in to_copy {
        let name = place.file_name().unwrap_or_default().to_string_lossy();
        let mut copy = dir.join(format!("{n}-{name}"));
        // Never overwrite a copy that an earlier rollback of this run kept.
        while fs.exists(&copy) {
            n += 1;
            copy = dir.join(format!("{n}-{name}"));
        }
        fs.copy(&place, &copy)?;
        kept.push(copy);
        n += 1;
    }
    Ok(kept)
}

/// Re-read every file named in a manifest's content entries and confirm that each is
/// byte-identical to the pre-migration original recorded in the manifest. Call this AFTER
/// `rollback` to produce a proof that the restore succeeded.
///
/// Returns one `VerifyResult` per content entry (non-empty sha256), one for the project folder
/// if a move-tree occurred, and one per renamed directory. The last set exists because
/// byte-identical originals say nothing about a copy left at the new name: that is how F-1 kept
/// passing this proof. Never short-circuits: all checks run regardless of individual failures so
/// the caller gets a complete picture.
pub fn verify_rollback(manifest_path: &Path, fs: &dyn FileSystem) -> Result<Vec<VerifyResult>> {
    let m = crate::backup::Manifest::load(fs, manifest_path)?;
    let mut out = Vec::new();

    // Folder-restoration check: present iff the plan included a move-tree step.
    let had_move_tree = m.entries.iter().any(|e| e.backup.starts_with("<move-tree"));
    if had_move_tree {
        let src = m.mv.src_abs.replace('\\', "/");
        let dst = m.mv.dst_abs.replace('\\', "/");
        let src_present = fs.exists(Path::new(&src));
        let dst_absent = !fs.exists(Path::new(&dst));
        let ok = src_present && dst_absent;
        out.push(VerifyResult {
            check: format!("folder restored {src}"),
            ok,
            detail: if ok {
                format!("src {src} present, dst {dst} absent")
            } else {
                format!(
                    "expected src {src} present ({src_present}) and dst {dst} absent ({})",
                    !dst_absent
                )
            },
        });
    }

    // Renamed-directory checks: the old name is back and the new name is gone.
    for e in &m.entries {
        if !e.backup.starts_with("<dir-rename") {
            continue;
        }
        let to = rename_destination(&e.original, e.rename_to.as_deref(), &m.mv.dst_abs);
        let old_present = fs.is_dir(Path::new(&e.original));
        let new_absent = !fs.exists(&to);
        let ok = old_present && new_absent;
        out.push(VerifyResult {
            check: format!("directory restored {}", e.original),
            ok,
            detail: if ok {
                format!("{} present, {} absent", e.original, to.display())
            } else {
                format!(
                    "expected {} present ({old_present}) and {} absent ({new_absent})",
                    e.original,
                    to.display()
                )
            },
        });
    }

    // Per-file content checks: skip markers (empty sha256 = not a content file).
    for e in &m.entries {
        if e.sha256.is_empty() {
            continue;
        }
        let check = format!("restored {}", e.original);
        let orig_path = Path::new(&e.original);
        if !fs.exists(orig_path) {
            out.push(VerifyResult {
                check,
                ok: false,
                detail: format!("file missing at {}", e.original),
            });
            continue;
        }
        match fs.read(orig_path) {
            Err(err) => {
                out.push(VerifyResult {
                    check,
                    ok: false,
                    detail: format!("read error at {}: {err}", e.original),
                });
            }
            Ok(bytes) => {
                let got: String = Sha256::digest(&bytes)
                    .iter()
                    .map(|x| format!("{x:02x}"))
                    .collect();
                let ok = got == e.sha256;
                out.push(VerifyResult {
                    check,
                    ok,
                    detail: if ok {
                        "byte-identical to pre-migration".into()
                    } else {
                        format!("expected {} got {}", e.sha256, got)
                    },
                });
            }
        }
    }

    Ok(out)
}

/// Resolve the file a user handed to `rollback --report` to the backup manifest (AR-05).
///
/// Apply prints `report: ...report.json` and the rollback flag is literally named
/// `--report`, so the natural invocation passes report.json - which is a different shape
/// (applied/verify/backup_dir) sitting NEXT to the manifest. Accept either: a manifest is
/// returned as-is; a report dereferences to its sibling manifest.json; anything else
/// refuses as unrecognized format (exit 4), never a panic.
pub fn resolve_manifest_path(fs: &dyn FileSystem, given: &Path) -> Result<PathBuf> {
    let v: serde_json::Value = serde_json::from_slice(&fs.read(given)?)
        .map_err(|e| AwtError::UnrecognizedFormat(format!("{}: {e}", given.display())))?;
    if v.get("src_abs").is_some_and(|s| s.is_string())
        && v.get("entries").is_some_and(|e| e.is_array())
    {
        return Ok(given.to_path_buf());
    }
    if v.get("backup_dir").is_some_and(|s| s.is_string()) {
        let sibling = given.with_file_name("manifest.json");
        if fs.exists(&sibling) {
            return Ok(sibling);
        }
        return Err(AwtError::UnrecognizedFormat(format!(
            "{} looks like an apply report but no manifest.json sits next to it",
            given.display()
        )));
    }
    Err(AwtError::UnrecognizedFormat(format!(
        "{} is neither a backup manifest (src_abs/entries) nor an apply report (backup_dir)",
        given.display()
    )))
}

/// Undo a run from its backup manifest. Refuses, before any change, when that would delete content
/// that is newer than the run.
///
/// Returns the copies it made of files it replaced. There are some only when the manifest does not
/// say how the run left its files, so that rollback could not tell whether they held anything newer.
pub fn rollback(manifest_path: &Path, fs: &dyn FileSystem) -> Result<Vec<PathBuf>> {
    restore(manifest_path, fs, Newer::Refuse)
}

/// The undo that a failed run does by itself. It does not refuse because of newer content, and
/// returns the copies it made of it.
pub(crate) fn undo_own_run(manifest_path: &Path, fs: &dyn FileSystem) -> Result<Vec<PathBuf>> {
    restore(manifest_path, fs, Newer::KeepCopy)
}

fn restore(manifest_path: &Path, fs: &dyn FileSystem, on_newer: Newer) -> Result<Vec<PathBuf>> {
    let v: serde_json::Value = serde_json::from_slice(&fs.read(manifest_path)?)
        .map_err(|e| AwtError::UnrecognizedFormat(e.to_string()))?;
    // Missing keys refuse instead of panicking: a direct core caller may skip the CLI's
    // resolve_manifest_path, and a wrong-shape file must never take down the process.
    let bad_shape = || {
        AwtError::UnrecognizedFormat(format!(
            "{} is not a backup manifest (missing src_abs/dst_abs/entries)",
            manifest_path.display()
        ))
    };
    let src = v["src_abs"]
        .as_str()
        .ok_or_else(bad_shape)?
        .replace('\\', "/");
    let dst_abs_raw = v["dst_abs"].as_str().ok_or_else(bad_shape)?.to_string();
    let dst = dst_abs_raw.replace('\\', "/");
    let entries = v["entries"].as_array().ok_or_else(bad_shape)?;
    // 0. Preflight (2026-07-31 adversarial review). Validate EVERY entry and verify EVERY
    //    content backup BEFORE the first rename, write, or removal. The previous version
    //    ran these checks inline during the restore loop, so a corrupted backup or
    //    malformed entry at position N was discovered only after the folder and state
    //    dirs had been renamed back and N-1 files restored - an error that stranded a
    //    half-recovered filesystem. After this pass, the mutation steps below operate on
    //    a manifest that is known-good end to end; their inline checks remain only as
    //    defense against files changing between here and there.
    const KNOWN_MARKERS: [&str; 3] = ["<dir-rename", "<move-tree", "<merge-dir"];
    for e in entries {
        let backup = e["backup"].as_str().ok_or_else(bad_shape)?;
        let original = e["original"].as_str().ok_or_else(bad_shape)?;
        if backup.starts_with('<') {
            // A marker this version does not recognize came from a different or tampered
            // producer; guessing its semantics mid-restore is how data gets lost.
            if !KNOWN_MARKERS.iter().any(|m| backup.starts_with(m)) {
                return Err(AwtError::UnrecognizedFormat(format!(
                    "unknown marker entry '{backup}' in {}; refusing to guess what it \
                     means for the restore",
                    manifest_path.display()
                )));
            }
            continue;
        }
        // Content entry: the hash is mandatory (restoring unverified bytes is not a
        // recovery), and the backup must exist and match it before anything moves.
        let want = e["sha256"].as_str().unwrap_or_default();
        if want.is_empty() {
            return Err(AwtError::UnrecognizedFormat(format!(
                "content entry for {original} has no sha256; refusing to restore \
                 unverified bytes"
            )));
        }
        let bytes = fs.read(Path::new(backup))?;
        let got: String = Sha256::digest(&bytes)
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect();
        if got != want {
            return Err(AwtError::VerifyFailed(format!(
                "backup corrupted: {backup}"
            )));
        }
    }
    // A live session can recreate an old folder after apply. Merging blind could clobber either
    // side, so refuse, and refuse here: discovering this in step 1.5 would come after the project
    // folder had already moved back, stranding a half-recovered filesystem.
    for e in entries {
        if !e["backup"]
            .as_str()
            .unwrap_or_default()
            .starts_with("<dir-rename")
        {
            continue;
        }
        let old_dir = e["original"].as_str().ok_or_else(bad_shape)?;
        let new_dir = rename_destination(old_dir, e["to"].as_str(), &dst_abs_raw);
        if fs.exists(&new_dir) && fs.exists(Path::new(old_dir)) {
            return Err(AwtError::VerifyFailed(format!(
                "rollback: both {old_dir} and {} exist; refusing to merge them - resolve \
                 manually, then re-run rollback. Nothing was changed",
                new_dir.display()
            )));
        }
    }
    // The last check, because it may write copies: everything above must already hold.
    let manifest = Manifest::load(fs, manifest_path)?;
    let kept = protect_newer_content(&manifest, manifest_path, fs, on_newer)?;
    // 1. Move the real project FOLDER back, but ONLY if this run actually moved it. A folder
    //    move is recorded as a <move-tree> marker; an `associate` (which re-homes HISTORY via
    //    a merge or a rename but never moves the folder) records none. Without this gate, an
    //    associate into an EXISTING B - where B's folder is present on disk and A's is gone -
    //    would satisfy `exists(dst) && !exists(src)` and spuriously rename B's real folder onto
    //    A's path, corrupting B. Scope the move-back strictly to genuine folder moves.
    let had_move_tree = entries.iter().any(|e| {
        e["backup"]
            .as_str()
            .unwrap_or_default()
            .starts_with("<move-tree")
    });
    if had_move_tree && fs.exists(Path::new(&dst)) && !fs.exists(Path::new(&src)) {
        fs.rename(Path::new(&dst), Path::new(&src))?;
    }
    // 1.5. Rename each renamed project-state DIRECTORY back, wholesale, BEFORE any file
    //      restore (AC-54). The rename that apply performed left every byte on disk under the
    //      new name - sidecars included - so renaming the directory back is the only rollback
    //      that provably returns the COMPLETE tree, not just the manifested files. The first
    //      shipped version instead restored manifested files into a recreated old dir and then
    //      remove_dir_all'd the new dir, which destroyed every unbacked sidecar during the
    //      undo. Order matters: the restore in step 2 writes into the old paths, so the old
    //      dir must exist again first, and creating it by restore-then-delete is exactly the
    //      bug this replaces.
    for e in entries {
        if !e["backup"]
            .as_str()
            .unwrap_or_default()
            .starts_with("<dir-rename")
        {
            continue;
        }
        let old_dir = e["original"].as_str().ok_or_else(bad_shape)?;
        let new_dir = rename_destination(old_dir, e["to"].as_str(), &dst_abs_raw);
        let new_exists = fs.exists(&new_dir);
        let old_exists = fs.exists(Path::new(old_dir));
        match (new_exists, old_exists) {
            // The normal post-apply state: rename the whole tree back.
            (true, false) => fs.rename(&new_dir, Path::new(old_dir))?,
            // Apply failed before this dir was renamed: nothing to undo here.
            (false, true) | (false, false) => {}
            // The preflight refused this. Reaching it means the folder appeared since then.
            (true, true) => {
                return Err(AwtError::VerifyFailed(format!(
                    "rollback: both {old_dir} and {} exist; refusing to merge them - \
                     resolve manually, then re-run rollback",
                    new_dir.display()
                )));
            }
        }
    }
    // 2. restore each backed-up file to its original path (over the renamed-back tree, so
    //    rewritten files get their pre-migration bytes while untouched sidecars are already
    //    home)
    for e in entries {
        let original = e["original"].as_str().ok_or_else(bad_shape)?;
        let backup = e["backup"].as_str().ok_or_else(bad_shape)?;
        if backup.starts_with("<dir-rename")
            || backup.starts_with("<move-tree")
            || backup.starts_with("<merge-dir")
        {
            continue; // markers: whole-tree restore (above) or un-merge (below) handle these
        }
        let bytes = fs.read(Path::new(backup))?;
        let want = e["sha256"].as_str().unwrap_or_default();
        let got: String = Sha256::digest(&bytes)
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect();
        if !want.is_empty() && got != want {
            return Err(AwtError::VerifyFailed(format!(
                "backup corrupted: {backup}"
            )));
        }
        fs.write(Path::new(original), &bytes)?;
    }
    // (The old step 3 - remove_dir_all on the new-encoded dir - is gone. Step 1.5's
    //  rename-back both restores the tree and leaves nothing to remove. That holds for every
    //  renamed directory only because step 1.5 reads each one's recorded destination: while it
    //  derived them from encode(src), plugin-state folders were skipped and stayed (F-1).
    //  verify_rollback now checks this rather than trusting it.)
    // 4. Un-merge (the merge counterpart of the dir handling above). For a merge into an existing B, step 2
    //    already restored A's files to their pre-merge paths under E--A; here we remove EXACTLY
    //    the copies that were merged into B, addressed by RELATIVE path, and nothing else. B's
    //    own transcripts were never backed up, so they never appear in `entries` and are never
    //    removed. This is deliberately NOT the wholesale remove_dir_all used for <dir-rename>
    //    above - doing that to a merge target would destroy B's own history. Any now-empty
    //    subdirectory left behind in B is acceptable v1 residue; removing B's dirs is not worth
    //    the risk. (A relative path from A can alias one of B's own files: MEMORY.md has a
    //    fixed name. Plan refuses that, and apply re-checks after its snapshot, because reaching
    //    this step with an alias would remove B's file.)
    for e in entries {
        if !e["backup"]
            .as_str()
            .unwrap_or_default()
            .starts_with("<merge-dir")
        {
            continue;
        }
        let from = e["original"]
            .as_str()
            .ok_or_else(bad_shape)?
            .replace('\\', "/");
        let to = merge_destination(&from, &dst_abs_raw);
        let prefix = format!("{from}/");
        for e2 in entries {
            // Only real content entries (nonempty sha256) name files that came from A; markers
            // and the merge marker itself carry an empty sha256 and are skipped.
            if e2["sha256"].as_str().unwrap_or_default().is_empty() {
                continue;
            }
            let orig2 = e2["original"]
                .as_str()
                .ok_or_else(bad_shape)?
                .replace('\\', "/");
            if let Some(rel) = orig2.strip_prefix(&prefix) {
                let merged = to.join(rel);
                if fs.exists(&merged) {
                    fs.remove_file(&merged)?;
                }
            }
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::apply;
    use crate::fs::{FileSystem, MemoryFileSystem};
    use crate::model::Move;
    use crate::plan::{build_plan, PlanOpts};
    use std::path::Path;

    #[test]
    fn rollback_restores_pre_move_bytes() {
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
        let plan = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap();
        apply(&plan, &fs, Path::new("/backup"), "T").unwrap();
        rollback(Path::new("/backup/awt-T/manifest.json"), &fs).unwrap();
        assert!(fs.exists(Path::new("E:/Projects/A/f.txt")));
        assert!(!fs.exists(Path::new("E:/Projects/B/f.txt")));
        assert_eq!(
            fs.read(Path::new("/h/.claude/projects/E--Projects-A/s.jsonl"))
                .unwrap(),
            orig
        );
        // A rollback must leave no trace of the move: the new-encoded transcript dir created
        // by apply's rename must be gone, or rollback leaves exactly the orphan residue this
        // tool exists to detect (the old dir is restored above, so a lingering new dir is a
        // duplicate, not a recovery).
        assert!(
            !fs.exists(Path::new("/h/.claude/projects/E--Projects-B")),
            "new-encoded projects dir must be removed on rollback"
        );
    }

    // --- verify_rollback: positive test (all checks ok, anti-vacuity) ---

    #[test]
    fn verify_rollback_positive_all_checks_pass() {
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
        let plan = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap();
        apply(&plan, &fs, Path::new("/backup"), "T").unwrap();
        rollback(Path::new("/backup/awt-T/manifest.json"), &fs).unwrap();
        let results = verify_rollback(Path::new("/backup/awt-T/manifest.json"), &fs).unwrap();
        // Anti-vacuity: must have produced at least one check.
        assert!(
            !results.is_empty(),
            "verify_rollback returned an empty result set - vacuous proof"
        );
        // Every check must pass after a clean rollback.
        for r in &results {
            assert!(
                r.ok,
                "check failed after clean rollback: check={:?} detail={:?}",
                r.check, r.detail
            );
        }
    }

    // --- verify_rollback: negative test (tampered file flagged as failed) ---

    #[test]
    fn verify_rollback_negative_tampered_file_flagged() {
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
        let plan = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap();
        apply(&plan, &fs, Path::new("/backup"), "T").unwrap();
        rollback(Path::new("/backup/awt-T/manifest.json"), &fs).unwrap();
        // Tamper: overwrite the restored transcript with different bytes post-rollback.
        fs.write(
            Path::new("/h/.claude/projects/E--Projects-A/s.jsonl"),
            b"tampered content that does not match pre-migration hash",
        )
        .unwrap();
        let results = verify_rollback(Path::new("/backup/awt-T/manifest.json"), &fs).unwrap();
        let failed: Vec<_> = results.iter().filter(|r| !r.ok).collect();
        assert!(
            !failed.is_empty(),
            "tampered file must produce at least one failed check; all ok: {results:?}"
        );
        // The failed check detail must name the expected and actual hash.
        assert!(
            failed
                .iter()
                .any(|r| r.detail.contains("expected") && r.detail.contains("got")),
            "failed check detail must describe the hash mismatch: {failed:?}"
        );
    }
}
