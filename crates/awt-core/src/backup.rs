use crate::error::Result;
use crate::fs::FileSystem;
use crate::model::{Change, Move};
use crate::plan::Plan;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct ManifestEntry {
    pub original: String,
    pub backup: String,
    pub sha256: String,
    /// Where a `<dir-rename>` marker's directory went. None on every other entry, and on
    /// markers in manifests written before this field existed.
    pub rename_to: Option<String>,
    /// The hash of this file as the run left it. Rollback needs it to tell the run's own rewrite
    /// from content that is newer. None on markers, in manifests written before this field
    /// existed, and after an apply that did not finish.
    pub after: Option<String>,
}
pub struct Manifest {
    pub run_id: String,
    pub mv: Move,
    pub entries: Vec<ManifestEntry>,
}

pub(crate) fn hexd(b: &[u8]) -> String {
    let d = Sha256::digest(b);
    d.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn snapshot(
    plan: &Plan,
    fs: &dyn FileSystem,
    backup_root: &Path,
    run_id: &str,
) -> Result<Manifest> {
    let dir = backup_root.join(format!("awt-{run_id}"));
    fs.create_dir_all(&dir)?;
    let mut entries = Vec::new();
    for (i, c) in plan.changes.iter().enumerate() {
        match c {
            Change::RenameDir { from, to } => {
                // Snapshot runs BEFORE any rename, so `from` is the PRE-rename dir. Copy EVERY
                // file under it recursively - transcripts AND sidecars (AC-54). Two reasons:
                // the plan's RewriteFile paths are POST-rename and do not exist yet, so this
                // pass is how modified files actually get their originals captured (B-01); and
                // the manifest is verify_rollback's denominator, so a file absent here is a
                // file whose survival was never provable. The first shipped version copied
                // only top-level *.jsonl, which paired with the old delete-based rollback to
                // destroy nested sidecars during the undo.
                for (j, child) in crate::fs::walk_files_strict(fs, from)?
                    .into_iter()
                    .enumerate()
                {
                    backup_one(fs, &dir, &child, &format!("d{i}-{j}"), &mut entries)?;
                }
                entries.push(ManifestEntry {
                    original: from.to_string_lossy().into_owned(),
                    backup: format!("<dir-rename {i}>"),
                    sha256: String::new(),
                    // Recorded, not derived later: a plugin-state folder is named by a hash, and
                    // a transcript folder's stored spelling need not equal encode(src), so
                    // rollback cannot work this out from the old path (F-1).
                    rename_to: Some(to.to_string_lossy().into_owned()),
                    after: None,
                });
            }
            Change::MergeDir { from, .. } => {
                // A merge MOVES A's files into an existing B and then removes A, so - unlike
                // a rename, which leaves the bytes on disk under the new dir - the only way to
                // restore A is a full content backup of EVERY file under `from` (transcripts
                // AND sidecars), captured here PRE-merge. Each file's `original` is its real
                // pre-merge path; rollback restores those bytes and, via the marker below,
                // removes exactly these files' relative paths from B (never B's own files).
                for (j, child) in crate::fs::walk_files_strict(fs, from)?
                    .into_iter()
                    .enumerate()
                {
                    backup_one(fs, &dir, &child, &format!("m{i}-{j}"), &mut entries)?;
                }
                entries.push(ManifestEntry {
                    original: from.to_string_lossy().into_owned(),
                    backup: format!("<merge-dir {i}>"),
                    sha256: String::new(),
                    rename_to: None,
                    after: None,
                });
            }
            Change::RewriteFile { path, .. } => {
                backup_one(fs, &dir, path, &format!("f{i}"), &mut entries)?
            }
            Change::RenameJsonKey { path, .. } | Change::RewriteJsonArrayValue { path, .. } => {
                backup_one(fs, &dir, path, &format!("j{i}"), &mut entries)?
            }
            Change::MoveTree { from, .. } => {
                entries.push(ManifestEntry {
                    original: from.to_string_lossy().into_owned(),
                    backup: format!("<move-tree {i}>"),
                    sha256: String::new(),
                    rename_to: None,
                    after: None,
                });
            }
        }
    }
    let m = Manifest {
        run_id: run_id.to_string(),
        mv: plan.mv.clone(),
        entries,
    };
    write_manifest(fs, &dir, &m)?;
    Ok(m)
}

/// Copy one existing file into the backup dir and record a manifest entry. A plain helper -
/// NOT a closure - so it can borrow `entries` mutably per call (LEAD-06).
fn backup_one(
    fs: &dyn FileSystem,
    dir: &Path,
    orig: &Path,
    tag: &str,
    entries: &mut Vec<ManifestEntry>,
) -> Result<()> {
    if fs.is_file(orig) {
        let bytes = fs.read(orig)?;
        let bpath = dir.join(format!(
            "{tag}-{}",
            orig.file_name().unwrap().to_string_lossy()
        ));
        fs.write(&bpath, &bytes)?;
        entries.push(ManifestEntry {
            original: orig.to_string_lossy().into_owned(),
            backup: bpath.to_string_lossy().into_owned(),
            sha256: hexd(&bytes),
            rename_to: None,
            after: None,
        });
    }
    Ok(())
}

fn write_manifest(fs: &dyn FileSystem, dir: &Path, m: &Manifest) -> Result<()> {
    let json = serde_json::json!({
        "run_id": m.run_id,
        "src_abs": m.mv.src_abs, "dst_abs": m.mv.dst_abs,
        "entries": m.entries.iter().map(|e| {
            let mut entry = serde_json::json!({
                "original": e.original, "backup": e.backup, "sha256": e.sha256
            });
            if let Some(to) = &e.rename_to {
                entry["to"] = serde_json::json!(to);
            }
            if let Some(after) = &e.after {
                entry["after"] = serde_json::json!(after);
            }
            entry
        }).collect::<Vec<_>>(),
    });
    // Written beside and renamed over, because the manifest is written a second time once the run
    // is done. A write that stops halfway must not cost the only way to undo that run.
    let partial = dir.join("manifest.json.partial");
    fs.write(
        &partial,
        serde_json::to_vec_pretty(&json).unwrap().as_slice(),
    )?;
    fs.rename(&partial, &dir.join("manifest.json"))?;
    Ok(())
}

/// Path spelling for comparing two paths of one manifest: separators and case do not count.
fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

/// How a run leaves each backed-up file, carried forward from the snapshot through the run's own
/// edits. Reading the files again at the end would be simpler and wrong: a message that a session
/// added during the run would then count as the run's own work.
pub(crate) struct Expected(HashMap<String, String>);

impl Expected {
    pub(crate) fn new(m: &Manifest) -> Expected {
        let content = m.entries.iter().filter(|e| !e.sha256.is_empty());
        Expected(
            content
                .map(|e| (path_key(&m.applied_path(&e.original)), e.sha256.clone()))
                .collect(),
        )
    }

    /// The run read `before` at `path` and wrote `after`. When `before` is not what the snapshot
    /// leads to, the old hash stays, so rollback will see a file that it does not know.
    pub(crate) fn rewrote(&mut self, path: &Path, before: &[u8], after: &[u8]) {
        if let Some(hash) = self.0.get_mut(&path_key(path)) {
            if *hash == hexd(before) {
                *hash = hexd(after);
            }
        }
    }
}

/// Add to the manifest how the finished run left each file.
pub(crate) fn record_after(
    fs: &dyn FileSystem,
    backup_dir: &Path,
    mut m: Manifest,
    expected: &Expected,
) -> Result<()> {
    for i in 0..m.entries.len() {
        if m.entries[i].sha256.is_empty() {
            continue;
        }
        let path = m.applied_path(&m.entries[i].original);
        m.entries[i].after = expected.0.get(&path_key(&path)).cloned();
    }
    write_manifest(fs, backup_dir, &m)
}

impl Manifest {
    /// Where the run put a file that it found at `original`: under the new name of a renamed
    /// folder, in the folder it was merged into, or still in its place.
    pub(crate) fn applied_path(&self, original: &str) -> PathBuf {
        let original_norm = original.replace('\\', "/");
        for e in &self.entries {
            let to = if e.backup.starts_with("<dir-rename") {
                crate::rollback::rename_destination(
                    &e.original,
                    e.rename_to.as_deref(),
                    &self.mv.dst_abs,
                )
            } else if e.backup.starts_with("<merge-dir") {
                crate::rollback::merge_destination(&e.original, &self.mv.dst_abs)
            } else {
                continue;
            };
            let prefix = format!("{}/", e.original.replace('\\', "/"));
            if let Some(rel) = original_norm.strip_prefix(&prefix) {
                return to.join(rel);
            }
        }
        PathBuf::from(original)
    }

    /// Reconstruct a Manifest from a written manifest.json (used by rollback / verify later).
    pub fn load(fs: &dyn FileSystem, path: &Path) -> Result<Manifest> {
        let v: serde_json::Value = serde_json::from_slice(&fs.read(path)?)
            .map_err(|e| crate::error::AwtError::UnrecognizedFormat(e.to_string()))?;
        let entries = v["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|e| ManifestEntry {
                original: e["original"].as_str().unwrap_or_default().to_string(),
                backup: e["backup"].as_str().unwrap_or_default().to_string(),
                sha256: e["sha256"].as_str().unwrap_or_default().to_string(),
                rename_to: e["to"].as_str().map(str::to_string),
                after: e["after"].as_str().map(str::to_string),
            })
            .collect();
        Ok(Manifest {
            run_id: v["run_id"].as_str().unwrap_or_default().to_string(),
            mv: Move {
                src_abs: v["src_abs"].as_str().unwrap_or_default().to_string(),
                dst_abs: v["dst_abs"].as_str().unwrap_or_default().to_string(),
            },
            entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::MemoryFileSystem;
    use crate::model::Move;
    use crate::plan::{build_plan, PlanOpts};
    use std::path::Path;

    #[test]
    fn snapshot_backs_up_every_touched_file() {
        let fs = MemoryFileSystem::new();
        fs.write(
            Path::new("/h/.claude/projects/E--Projects-A/s.jsonl"),
            b"{\"cwd\":\"E:\\\\Projects\\\\A\"}\n",
        )
        .unwrap();
        fs.write(Path::new("E:/Projects/A/file.txt"), b"payload")
            .unwrap();
        let mv = Move {
            src_abs: "E:\\Projects\\A".into(),
            dst_abs: "E:\\Projects\\B".into(),
        };
        let opts = PlanOpts {
            force: false,
            move_folder: true,
        };
        let plan = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap();
        let m = snapshot(&plan, &fs, Path::new("/backup"), "TEST").unwrap();
        assert!(!m.entries.is_empty());
        assert!(fs.exists(Path::new("/backup/awt-TEST")));
    }

    #[test]
    fn snapshot_backs_up_every_old_transcript_with_sha256() {
        let fs = MemoryFileSystem::new();
        let body = b"{\"cwd\":\"E:\\\\Projects\\\\A\"}\n";
        fs.write(Path::new("/h/.claude/projects/E--Projects-A/s.jsonl"), body)
            .unwrap();
        fs.write(Path::new("E:/Projects/A/file.txt"), b"payload")
            .unwrap();
        let mv = Move {
            src_abs: "E:\\Projects\\A".into(),
            dst_abs: "E:\\Projects\\B".into(),
        };
        let opts = PlanOpts {
            force: false,
            move_folder: true,
        };
        let plan = build_plan(&fs, Path::new("/h"), &mv, &opts).unwrap();
        let m = snapshot(&plan, &fs, Path::new("/backup"), "TEST").unwrap();
        let e = m
            .entries
            .iter()
            .find(|e| e.original.ends_with("s.jsonl"))
            .expect("transcript backed up");
        assert_eq!(e.sha256, hexd(body));
        assert!(fs.exists(Path::new(&e.backup)));
    }
}
