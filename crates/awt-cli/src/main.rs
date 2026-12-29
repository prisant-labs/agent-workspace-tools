mod exit;

use awt_core::apply::{apply_verified, ApplyOpts};
use awt_core::associate::{associate, AssociateOpts};
use awt_core::backup::Manifest;
use awt_core::doctor::{doctor, scan};
use awt_core::error::AwtError;
use awt_core::fs::FileSystem;
use awt_core::fs::RealFileSystem;
use awt_core::model::Move;
use awt_core::plan::{build_plan, render_plan, PlanOpts};
use awt_core::rollback::{rollback, verify_rollback};
use awt_core::verify::verify;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "awt",
    version,
    about = "Move a project folder without orphaning its Claude state"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Home directory holding .claude and .claude.json
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    /// Emit machine-readable JSON instead of text
    #[arg(long, global = true)]
    json: bool,
    /// Backup root directory (default: system temp dir)
    #[arg(long, global = true)]
    backup_root: Option<PathBuf>,
    /// Proceed despite a worktree source or a live IDE lock (collisions still refuse)
    #[arg(long, global = true)]
    force: bool,
    /// Disable automatic rollback on apply failure
    #[arg(long, global = true)]
    no_auto_rollback: bool,
}
// AC-58 (2026-07-30): --recursive, --on-collision, and --scope were removed rather than left
// advertised-but-inert. keep-dest/keep-src silently bypassed the collision guard without
// implementing anything; --recursive silenced the nested-project warning while moving
// nothing (nested projects are now a hard refusal); minimal could never verify and full
// rewrote files verification did not cover. Reintroduction requires a real spec.

#[derive(Subcommand)]
enum Cmd {
    /// Report path-keyed state that references folders that no longer exist
    Doctor,
    /// Enumerate every project Claude has state for, with session counts and health
    List {
        /// Also write a self-contained HTML inventory to this path (the table is still printed)
        #[arg(long)]
        html: Option<PathBuf>,
    },
    /// List all state that references a project's absolute path
    Scan {
        /// Absolute path of the project to scan
        #[arg(long)]
        src: String,
    },
    /// Dry-run: print the changes that apply would make
    Plan {
        /// Absolute path of the project in its current location
        #[arg(long)]
        src: String,
        /// Absolute path of the intended new location
        #[arg(long)]
        dst: String,
    },
    /// Move src to dst and rewrite all Claude state
    Apply {
        /// Absolute path of the project in its current location
        #[arg(long)]
        src: String,
        /// Absolute path of the intended new location
        #[arg(long)]
        dst: String,
    },
    /// Check that Claude state correctly references dst after a move
    Verify {
        /// Original (old) absolute path
        #[arg(long)]
        src: String,
        /// New absolute path
        #[arg(long)]
        dst: String,
    },
    /// Restore pre-move state from a backup manifest
    Rollback {
        /// Path to the manifest.json or report.json written by a previous apply run
        #[arg(long)]
        report: PathBuf,
    },
    /// Repair damaged Claude state. Dry run by default; pass --apply to write
    Repair {
        /// Repair history entries whose drive letter was corrupted (values starting with "::")
        #[arg(long)]
        drive_letter: bool,
        /// Perform the repair. Without this the command writes nothing
        #[arg(long)]
        apply: bool,
    },
    /// Re-associate session history from one project path to another, and/or export a portable copy
    Associate {
        /// Source project absolute path (may no longer exist on disk)
        #[arg(long)]
        from: String,
        /// Destination project absolute path
        #[arg(long)]
        to: String,
        /// Subdirectory under --to for the exported archive (default: .claude-sessions)
        #[arg(long)]
        export_subdir: Option<String>,
        /// Disable the re-association step (export only)
        #[arg(long)]
        no_reassociate: bool,
        /// Disable the export step (reassociate only)
        #[arg(long)]
        no_export: bool,
    },
    /// Archive Claude session state before the 30-day auto-delete window
    Archive {
        /// Destination directory for archived data
        #[arg(long)]
        archive_dir: Option<PathBuf>,
        /// Archive a single session transcript (path to the .jsonl file)
        #[arg(long)]
        session: Option<PathBuf>,
        /// Install the awt SessionEnd hook in ~/.claude/settings.json (requires --archive-dir)
        #[arg(long)]
        install_hook: bool,
        /// Remove the awt SessionEnd hook from ~/.claude/settings.json
        #[arg(long)]
        uninstall_hook: bool,
        /// Set cleanupPeriodDays in ~/.claude/settings.json
        #[arg(long)]
        set_retention: Option<u32>,
        /// Allow setting cleanupPeriodDays to 0 (read issues #23710 and #62272 first)
        #[arg(long)]
        force_zero: bool,
        /// Request HTML rendering of archived sessions (reserved for future use)
        #[arg(long)]
        render: bool,
        /// Read SessionEnd hook context from stdin as JSON and archive the transcript_path field
        #[arg(long)]
        hook_stdin: bool,
    },
}

fn home_of(cli: &Cli) -> Option<PathBuf> {
    cli.home.clone().or_else(|| {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    })
}

fn print_doctor(rep: &awt_core::doctor::DoctorReport, json: bool) {
    let render = |s: &awt_core::model::Stale| serde_json::json!({ "store": s.store, "reference": s.reference, "location": s.location });
    if json {
        println!(
            "{}",
            serde_json::json!({
                "stale": rep.stale.iter().map(render).collect::<Vec<_>>(),
                "report_only": rep.report_only.iter().map(render).collect::<Vec<_>>(),
                "unresolved": rep.unresolved.iter()
                    .map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
                "warnings": rep.warnings,
            })
        );
        return;
    }
    println!("Stale references: {}", rep.stale.len());
    for s in &rep.stale {
        println!("  [{}] {} @ {}", s.store, s.reference, s.location);
    }
    // Report-only findings live in regions no adapter owns, so they are surfaced but never
    // rewritten. Kept under their own heading so the "Stale references" count above stays a
    // count of what the tool can actually fix, not a mix of fixable state and mere mentions.
    println!("Report only (never rewritten): {}", rep.report_only.len());
    for s in &rep.report_only {
        println!("  [{}] {} @ {}", s.store, s.reference, s.location);
    }
    // Unresolvable dirs are not a fault to fix - they are dirs whose transcripts never
    // recorded a cwd, so there is nothing to resolve them against. Reported, never guessed.
    println!("Unresolvable project dirs: {}", rep.unresolved.len());
    for p in &rep.unresolved {
        println!("  {}", p.display());
    }
    // Shapes an adapter recognized and deliberately declined to act on. Distinct from stale
    // (a reference that is dead) and from report-only (a region no adapter owns): these are
    // inside an owned region and were skipped on purpose. Printed only when non-empty so the
    // channel keeps its signal.
    if !rep.warnings.is_empty() {
        println!("Warnings: {}", rep.warnings.len());
        for w in &rep.warnings {
            println!("  {w}");
        }
    }
}

fn print_scan(rep: &awt_core::doctor::ScanReport, src: &str, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "src": src,
                "hits": rep.hits.iter().map(|h| serde_json::json!({
                    "store": h.store, "detail": h.detail,
                    "target": h.target.to_string_lossy()
                })).collect::<Vec<_>>(),
            })
        );
        return;
    }
    println!("Hits for {src}: {}", rep.hits.len());
    for h in &rep.hits {
        println!("  [{}] {} -> {}", h.store, h.detail, h.target.display());
    }
}

fn plan_opts(cli: &Cli) -> PlanOpts {
    PlanOpts {
        force: cli.force,
        move_folder: true,
    }
}

/// Names one run's backup folder. Seconds plus the process id: with seconds alone, two runs in
/// the same second shared a folder, and one could overwrite the backup the other's rollback needs.
fn pick_run_id() -> String {
    format!(
        "{}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        std::process::id()
    )
}

/// Token that names the temp files of one archive run. Seconds plus the process id, so two
/// runs that start in the same second (a hook and a sweep) never share a temp name.
fn archive_run_token() -> String {
    format!(
        "{}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        std::process::id()
    )
}

/// Turn `--archive-dir` into an absolute path with `.` and `..` removed lexically. A relative
/// or `..` spelling would otherwise defeat the guard that keeps the archive from copying
/// itself, and a hook would record a path that means something else from another folder.
/// Done here, not in awt-core, because the core tests use paths such as `/arch` on an
/// in-memory filesystem that `absolute` would rewrite on Windows.
/// One spelling of a project path: absolute, in the platform's separators, with no `.` or `..`
/// and no trailing separator. Every store compares and encodes this text, and transcripts record
/// the platform spelling. A trailing separator or forward slashes used to change the encoded name
/// or miss the rewrite, and verification then passed with state left behind.
fn project_path(path: &str) -> awt_core::error::Result<String> {
    let abs = std::path::absolute(path).map_err(AwtError::Io)?;
    let text = abs.to_str().ok_or_else(|| {
        AwtError::Locked(format!(
            "the path {path} is not valid Unicode, so it cannot be used"
        ))
    })?;
    let plain = match text.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(unc) => format!(r"\\{unc}"),
            None => rest.to_string(),
        },
        None => text.to_string(),
    };
    Ok(awt_core::paths::trim_separators(&plain).to_string())
}

/// Warnings go to stderr, so that stdout stays parseable under `--json`.
fn print_warnings(warnings: &[String]) {
    for w in warnings {
        eprintln!("warning: {w}");
    }
}

fn absolute_archive_dir(dir: &std::path::Path) -> awt_core::error::Result<PathBuf> {
    use std::path::Component;
    let abs = std::path::absolute(dir).map_err(AwtError::Io)?;
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                // `pop` refuses to remove a root or prefix, so `/..` stays at the root.
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// Fail with exit 1 when the sweep could not WRITE into the archive folder. Read failures
/// stay at exit 0 because a live session holding its own file is expected. Called after the
/// result is printed, so the output is complete either way.
fn write_failures_to_error(r: &awt_core::archive::ArchiveReport) -> awt_core::error::Result<()> {
    if r.write_failed > 0 {
        return Err(AwtError::Io(std::io::Error::other(format!(
            "{} file(s) could not be written to the archive folder",
            r.write_failed
        ))));
    }
    Ok(())
}

fn health_to_str(h: &awt_core::list::Health) -> &'static str {
    match h {
        awt_core::list::Health::Ok => "ok",
        awt_core::list::Health::Stale => "stale",
        awt_core::list::Health::Unresolved => "unresolved",
    }
}

/// Warn on stderr (non-fatal) if the chosen archive directory appears to live
/// under a known cloud-sync root. Uses path-segment-boundary matching so that
/// a folder named "OneDriveFoo" does not trigger the warning for "OneDrive".
fn warn_if_cloud_synced(dir: &std::path::Path) {
    let dir_norm = dir.to_string_lossy().replace('\\', "/").to_lowercase();
    let vars = [
        "OneDrive",
        "OneDriveConsumer",
        "OneDriveCommercial",
        "Dropbox",
    ];
    for var in &vars {
        if let Ok(val) = std::env::var(var) {
            let root = val.replace('\\', "/").to_lowercase();
            if dir_norm == root || dir_norm.starts_with(&format!("{root}/")) {
                eprintln!(
                    "warning: --archive-dir appears to be under a cloud-sync root (${var}); \
                     cloud-synced archives may upload sensitive session data"
                );
                return;
            }
        }
    }
}

fn run(cli: &Cli, fs: &RealFileSystem, home: &std::path::Path) -> awt_core::error::Result<()> {
    match &cli.cmd {
        Cmd::Doctor => {
            let r = doctor(fs, home)?;
            print_doctor(&r, cli.json);
            Ok(())
        }
        Cmd::List { html } => {
            // `list` reads; the report is the one thing it writes. Replacing whatever a mistyped
            // path names would make a read command destroy a file (F-2). Checked first, because
            // a first scan of a large home takes minutes and should not end in a refusal.
            if let Some(path) = html.as_deref().filter(|p| fs.exists(p)) {
                return Err(AwtError::DestinationExists(format!(
                    "{} (list --html never replaces a file; choose a new path, or delete this \
                     one first)",
                    path.display()
                )));
            }
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let recs = awt_core::list::list(fs, home, now_secs)?;
            if cli.json {
                let arr: Vec<_> = recs
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "cwd": r.cwd,
                            "encoded_dir": r.encoded_dir,
                            "sessions": r.sessions,
                            "bytes": r.bytes,
                            "oldest_days": r.oldest_days,
                            "newest_days": r.newest_days,
                            "json_keys": r.json_keys,
                            "github_paths": r.github_paths,
                            "history_lines": r.history_lines,
                            "plugin_dirs": r.plugin_dirs,
                            "todos": r.footprint.todos,
                            "file_history": r.footprint.file_history,
                            "health": health_to_str(&r.health),
                        })
                    })
                    .collect();
                println!("{}", serde_json::json!(arr));
            } else {
                print!("{}", awt_core::list::render_table(&recs));
            }
            if let Some(path) = html {
                let content = awt_core::list::render_html(&recs);
                fs.write(path, content.as_bytes())?;
            }
            Ok(())
        }
        Cmd::Scan { src } => {
            let src = &project_path(src)?;
            let r = scan(fs, home, src)?;
            print_scan(&r, src, cli.json);
            Ok(())
        }
        Cmd::Plan { src, dst } => {
            let (src, dst) = (&project_path(src)?, &project_path(dst)?);
            let mv = Move {
                src_abs: src.clone(),
                dst_abs: dst.clone(),
            };
            let plan = build_plan(fs, home, &mv, &plan_opts(cli))?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&plan.to_json()).unwrap());
            } else {
                print!("{}", render_plan(&plan));
            }
            Ok(())
        }
        Cmd::Apply { src, dst } => {
            let (src, dst) = (&project_path(src)?, &project_path(dst)?);
            let mv = Move {
                src_abs: src.clone(),
                dst_abs: dst.clone(),
            };
            let plan = build_plan(fs, home, &mv, &plan_opts(cli))?;
            let backup_root = cli.backup_root.clone().unwrap_or_else(std::env::temp_dir);
            let run_id = pick_run_id();
            let opts = ApplyOpts {
                run_id,
                auto_rollback: !cli.no_auto_rollback,
                force: cli.force,
            };
            let r = apply_verified(&plan, fs, &backup_root, &opts)?;
            print_warnings(&r.warnings);
            let doc = r.to_json();
            let doc_str = serde_json::to_string_pretty(&doc).unwrap();
            let report_path = backup_root.join(&r.backup_dir).join("report.json");
            fs.write(&report_path, doc_str.as_bytes())?;
            if cli.json {
                println!("{}", doc_str);
            } else {
                println!(
                    "applied {} changes; backup {}",
                    r.applied.len(),
                    r.backup_dir
                );
                println!("report: {}", report_path.display());
            }
            Ok(())
        }
        Cmd::Verify { src, dst } => {
            let (src, dst) = (&project_path(src)?, &project_path(dst)?);
            let mv = Move {
                src_abs: src.clone(),
                dst_abs: dst.clone(),
            };
            // Standalone verify has neither a manifest nor the original plan, so it runs the
            // store-level postconditions only; the plan-derived splice checks and folder
            // postconditions run in apply_verified, which has both.
            let results = verify(fs, home, &mv, None, None)?;
            let failed = results.iter().filter(|r| !r.ok).count();
            if cli.json {
                let checks: Vec<_> = results
                    .iter()
                    .map(
                        |r| serde_json::json!({ "check": r.check, "ok": r.ok, "detail": r.detail }),
                    )
                    .collect();
                let doc = serde_json::json!({
                    "src": src,
                    "dst": dst,
                    "checks": checks,
                    "failed": failed,
                    "ok": failed == 0,
                });
                println!("{}", serde_json::to_string_pretty(&doc).unwrap());
            } else {
                for r in &results {
                    println!(
                        "  [{}] {}: {}",
                        if r.ok { "ok" } else { "FAIL" },
                        r.check,
                        r.detail
                    );
                }
            }
            // The exit-code contract is independent of the output format: a failed
            // verification is exit 3 whether it was reported as prose or as JSON.
            if failed > 0 {
                return Err(AwtError::VerifyFailed(format!("{failed} failed")));
            }
            Ok(())
        }
        Cmd::Repair {
            drive_letter,
            apply,
        } => {
            // Each repair is a separately named and separately guarded transformation (D8), so
            // one has to be selected. Defaulting to "repair everything you can find" is exactly
            // the unbounded inference this tool exists not to do.
            if !*drive_letter {
                return Err(AwtError::Locked(
                    "nothing to do: select a repair, e.g. --drive-letter".into(),
                ));
            }
            let plan = awt_core::repair::build_repair_plan(fs, home)?;
            if !*apply {
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&plan.to_json()).unwrap());
                } else {
                    print!("{}", awt_core::repair::render_repair(&plan));
                    if !plan.repairs.is_empty() {
                        println!("\nDry run: nothing was written. Re-run with --apply to repair.");
                    }
                }
                return Ok(());
            }
            let backup_root = cli.backup_root.clone().unwrap_or_else(std::env::temp_dir);
            let run_id = pick_run_id();
            let r = awt_core::repair::apply_repair(&plan, fs, &backup_root, &run_id)?;
            if r.backup_dir.is_empty() {
                // Idempotent no-op: a repaired file has nothing left to repair.
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&plan.to_json()).unwrap());
                } else {
                    print!("{}", awt_core::repair::render_repair(&plan));
                }
                return Ok(());
            }
            let doc = r.to_json();
            let doc_str = serde_json::to_string_pretty(&doc).unwrap();
            let report_path = backup_root.join(&r.backup_dir).join("report.json");
            fs.write(&report_path, doc_str.as_bytes())?;
            if cli.json {
                println!("{}", doc_str);
            } else {
                println!(
                    "repaired {} history line(s) across {} value(s); backup {}",
                    plan.total_lines(),
                    plan.repairs.len(),
                    r.backup_dir
                );
                println!("report: {}", report_path.display());
                if !plan.unrepairable.is_empty() || !plan.ambiguous.is_empty() {
                    println!(
                        "declined: {} unrepairable, {} ambiguous (re-run without --apply for detail)",
                        plan.unrepairable.len(),
                        plan.ambiguous.len()
                    );
                }
            }
            Ok(())
        }
        Cmd::Rollback { report } => {
            // AR-05: apply prints the report.json path and this flag is named --report, so
            // accept either file; resolve to the manifest before touching anything.
            let manifest_path = awt_core::rollback::resolve_manifest_path(fs, report)?;
            let report = &manifest_path;
            let kept = rollback(report, fs)?;
            if !kept.is_empty() {
                // stderr, so that --json output is not disturbed.
                eprintln!(
                    "note: this backup does not say how the run left its files, so rollback could \
                     not tell whether they held anything newer. It kept a copy of the {} file(s) \
                     it replaced in {}",
                    kept.len(),
                    report.with_file_name("before-rollback").display()
                );
            }
            let results = verify_rollback(report, fs)?;
            // Load the manifest to get run_id for the report (manifest still present after rollback).
            let run_id = Manifest::load(fs, report)
                .map(|m| m.run_id)
                .unwrap_or_default();

            let failed = results.iter().filter(|r| !r.ok).count();
            let total = results.len();
            for r in &results {
                println!(
                    "  [{}] {}: {}",
                    if r.ok { "ok" } else { "FAIL" },
                    r.check,
                    r.detail
                );
            }
            let summary = if failed == 0 {
                format!("revert verified: {total}/{total} checks passed")
            } else {
                format!("FAILED: {failed}/{total} checks failed")
            };
            println!("{summary}");

            // Build the rollback report (serde_json::json! - no serde-derive).
            let report_json = serde_json::json!({
                "run_id": run_id,
                "checks": results.iter().map(|r| serde_json::json!({
                    "check": r.check,
                    "ok": r.ok,
                    "detail": r.detail,
                })).collect::<Vec<_>>(),
            });
            let report_str = serde_json::to_string_pretty(&report_json).unwrap();

            // Always write rollback-report.json next to the manifest.
            let rollback_report_path = report.with_file_name("rollback-report.json");
            fs.write(&rollback_report_path, report_str.as_bytes())?;

            if cli.json {
                println!("{report_str}");
            }

            if failed > 0 {
                return Err(AwtError::VerifyFailed(format!("{failed} checks failed")));
            }
            Ok(())
        }
        Cmd::Associate {
            from,
            to,
            export_subdir,
            no_reassociate,
            no_export,
        } => {
            let reassociate = !no_reassociate;
            let export = !no_export;
            if !reassociate && !export {
                return Err(AwtError::Locked(
                    "--no-reassociate and --no-export together leave nothing to do".into(),
                ));
            }
            let aopts = AssociateOpts {
                reassociate,
                export,
                export_subdir: export_subdir
                    .clone()
                    .unwrap_or_else(|| ".claude-sessions".into()),
                run_id: pick_run_id(),
            };
            let (from, to) = (&project_path(from)?, &project_path(to)?);
            let r = associate(fs, home, from, to, &aopts)?;
            print_warnings(&r.warnings);
            let export_loc = format!("{}/{}", to.replace('\\', "/"), aopts.export_subdir);
            // With no transcript to copy, the export does nothing. Never report an empty one.
            let exported = aopts.export
                && fs
                    .read_dir(std::path::Path::new(&export_loc))
                    .is_ok_and(|children| !children.is_empty());
            if cli.json {
                // The fourth mutating mode that printed prose under --json (the other
                // three were the archive settings paths; found 2026-07-31).
                println!(
                    "{}",
                    serde_json::json!({
                        "applied": r.applied.len(),
                        "backup_dir": if r.backup_dir.is_empty() {
                            serde_json::Value::Null
                        } else {
                            serde_json::Value::String(r.backup_dir.clone())
                        },
                        "export": if exported {
                            serde_json::Value::String(export_loc.clone())
                        } else {
                            serde_json::Value::Null
                        },
                    })
                );
            } else {
                for line in associate_result_lines(&r, exported, &export_loc) {
                    println!("{line}");
                }
            }
            Ok(())
        }
        Cmd::Archive {
            archive_dir,
            session,
            install_hook,
            uninstall_hook,
            set_retention: days,
            force_zero,
            render,
            hook_stdin,
        } => {
            let archive_dir: Option<PathBuf> = match archive_dir {
                Some(d) => Some(absolute_archive_dir(d)?),
                None => None,
            };
            if *install_hook {
                let dir = archive_dir.clone().ok_or_else(|| {
                    AwtError::Locked("--archive-dir is required with --install-hook".into())
                })?;
                // A useless path must never be recorded in settings.json.
                awt_core::archive::check_archive_dir(home, &dir)?;
                let exe = std::env::current_exe().map_err(awt_core::error::AwtError::Io)?;
                awt_core::settings::install_session_end_hook(fs, home, &exe, &dir)?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "hook_installed": true,
                            "archive_dir": dir.to_string_lossy(),
                        })
                    );
                } else {
                    println!("awt SessionEnd hook installed in ~/.claude/settings.json");
                }
                return Ok(());
            }
            if *uninstall_hook {
                awt_core::settings::uninstall_session_end_hook(fs, home)?;
                if cli.json {
                    println!("{}", serde_json::json!({ "hook_removed": true }));
                } else {
                    println!("awt SessionEnd hook removed from ~/.claude/settings.json");
                }
                return Ok(());
            }
            if let Some(d) = days {
                awt_core::settings::set_retention(fs, home, *d, *force_zero)?;
                if cli.json {
                    println!("{}", serde_json::json!({ "cleanup_period_days": d }));
                } else {
                    println!("cleanupPeriodDays set to {d}");
                }
                eprintln!(
                    "note: issues #23710 and #62272 warn against setting this to 0; \
                     minimum safe value is 1"
                );
                return Ok(());
            }
            if *hook_stdin {
                let dir = archive_dir.clone().ok_or_else(|| {
                    AwtError::Locked("--archive-dir is required with --hook-stdin".into())
                })?;
                let mut input = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut input)
                    .map_err(awt_core::error::AwtError::Io)?;
                let json: serde_json::Value = serde_json::from_str(&input).map_err(|e| {
                    AwtError::UnrecognizedFormat(format!("hook stdin is not valid JSON: {e}"))
                })?;
                let transcript_path = json["transcript_path"].as_str().ok_or_else(|| {
                    AwtError::UnrecognizedFormat(
                        "hook stdin JSON missing 'transcript_path' field".into(),
                    )
                })?;
                check_transcript_confinement(transcript_path, home)?;
                warn_if_cloud_synced(&dir);
                let opts = awt_core::archive::ArchiveOpts {
                    archive_dir: dir,
                    render: *render,
                    run_token: archive_run_token(),
                };
                let r = awt_core::archive::archive_session(
                    fs,
                    home,
                    std::path::Path::new(transcript_path),
                    &opts,
                )?;
                // Hook mode exits 0 for read and write failures alike, so a full disk
                // cannot make Claude Code report a failing hook. The full sweep retries.
                print_archive_result(&r, cli.json);
                return Ok(());
            }
            if let Some(transcript) = session.as_ref() {
                let dir = archive_dir.clone().ok_or_else(|| {
                    AwtError::Locked("--archive-dir is required with --session".into())
                })?;
                warn_if_cloud_synced(&dir);
                let opts = awt_core::archive::ArchiveOpts {
                    archive_dir: dir,
                    render: *render,
                    run_token: archive_run_token(),
                };
                let r = awt_core::archive::archive_session(fs, home, transcript, &opts)?;
                print_archive_result(&r, cli.json);
                return write_failures_to_error(&r);
            }
            let dir = archive_dir
                .clone()
                .ok_or_else(|| AwtError::Locked("--archive-dir is required for archive".into()))?;
            warn_if_cloud_synced(&dir);
            let opts = awt_core::archive::ArchiveOpts {
                archive_dir: dir,
                render: *render,
                run_token: archive_run_token(),
            };
            let r = awt_core::archive::archive_all(fs, home, &opts)?;
            print_archive_result(&r, cli.json);
            write_failures_to_error(&r)
        }
    }
}

/// Print an archive summary, honoring --json (AR-07: archive was the one subcommand that
/// advertised --json but always emitted the text line).
fn print_archive_result(r: &awt_core::archive::ArchiveReport, json: bool) {
    // Each failed file goes to stderr with its reason, whatever the output format. The caller
    // decides the exit code: a write failure exits 1 on a sweep or `--session`, a read failure
    // never does (see docs/reference/commands.md, `awt archive`).
    for f in &r.failures {
        eprintln!("archive failed: {}: {}", f.path.display(), f.reason);
    }
    if json {
        println!(
            "{}",
            serde_json::json!({ "copied": r.copied, "skipped": r.skipped, "failed": r.failed })
        );
    } else {
        println!(
            "archived: {} copied, {} skipped, {} failed",
            r.copied, r.skipped, r.failed
        );
    }
}

/// Build the output lines for a completed `associate` command.
/// Prints the backup path when a reassociation ran; otherwise prints the export location.
fn associate_result_lines(
    r: &awt_core::report::Report,
    export: bool,
    export_loc: &str,
) -> Vec<String> {
    let mut lines = vec![format!(
        "associate complete: {} changes applied",
        r.applied.len()
    )];
    if !r.backup_dir.is_empty() {
        lines.push(format!("backup {}", r.backup_dir));
    } else if export {
        lines.push(format!("export {export_loc}"));
    }
    lines
}

/// Verify that `transcript_path` is under `home/.claude/projects` SEMANTICALLY, not just
/// lexically (AC-61).
///
/// The first shipped version lowercased both strings and prefix-compared them, which a path
/// like `<projects>/../../../outside/x.jsonl` defeats: it starts with the accepted prefix as
/// bytes and escapes it on resolution. Hook input arrives from outside this process, so it
/// gets the full treatment: reject parent-directory components outright, then canonicalize
/// both sides (resolving links and relative hops against the real filesystem) and require
/// containment of the RESOLVED path. Canonicalization also neutralizes a symlinked transcript
/// pointing out of the tree.
fn check_transcript_confinement(
    transcript_path: &str,
    home: &std::path::Path,
) -> awt_core::error::Result<()> {
    use std::path::Component;
    let refuse = |why: &str| {
        Err(AwtError::UnrecognizedFormat(format!(
            "transcript_path '{transcript_path}' {why}; hook-stdin input may be malformed \
             or malicious"
        )))
    };
    let tp = std::path::Path::new(transcript_path);
    if tp
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return refuse("contains '..' or '.' components");
    }
    let projects_root = home.join(".claude").join("projects");
    // Canonicalize BOTH sides so \\?\-prefixing, 8.3 short names, case, and links are all
    // resolved the same way before comparing. The transcript must exist to be archived, so
    // a canonicalize failure is itself a refusal, not a pass.
    let (Ok(canon_tp), Ok(canon_root)) = (
        std::fs::canonicalize(tp),
        std::fs::canonicalize(&projects_root),
    ) else {
        return refuse("or the projects root could not be resolved on disk");
    };
    let tp_norm = canon_tp.to_string_lossy().to_lowercase();
    let root_norm = canon_root.to_string_lossy().to_lowercase();
    if !tp_norm.starts_with(&format!("{root_norm}{}", std::path::MAIN_SEPARATOR)) {
        return refuse("resolves outside ~/.claude/projects");
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let fs = RealFileSystem;

    let Some(home) = home_of(&cli) else {
        eprintln!("error: no home directory found; pass --home explicitly");
        return ExitCode::from(1);
    };

    match run(&cli, &fs, &home) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(exit::code_for(&e) as u8)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Finding 8 + AC-61 tests: hook-stdin transcript path confinement ---
    //
    // These build REAL temp trees because the confinement is now semantic: paths are
    // canonicalized against the actual filesystem before comparison (the earlier lexical
    // prefix check accepted `<projects>/../../outside` because it starts with the accepted
    // bytes). Consequently a path that does not exist cannot pass either.

    /// Real home with a real transcript under projects, plus a real file outside.
    /// Returns (home_dir, inside_transcript, outside_file).
    fn confinement_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let proj = home.path().join(".claude").join("projects").join("E--p");
        std::fs::create_dir_all(&proj).unwrap();
        let inside = proj.join("session.jsonl");
        std::fs::write(&inside, b"{}\n").unwrap();
        let outside = home.path().join("outside.jsonl");
        std::fs::write(&outside, b"{}\n").unwrap();
        (home, inside, outside)
    }

    #[test]
    fn transcript_confinement_accepts_a_real_path_under_projects() {
        let (home, inside, _) = confinement_fixture();
        assert!(
            check_transcript_confinement(inside.to_str().unwrap(), home.path()).is_ok(),
            "a real transcript under projects must be accepted"
        );
    }

    #[test]
    fn transcript_confinement_rejects_a_real_path_outside_projects() {
        let (home, _, outside) = confinement_fixture();
        assert!(
            check_transcript_confinement(outside.to_str().unwrap(), home.path()).is_err(),
            "a path outside projects must be rejected"
        );
    }

    /// The AC-61 case: lexically under the accepted prefix, escapes on resolution. The old
    /// lowercase-prefix check accepted this.
    #[test]
    fn transcript_confinement_rejects_dotdot_escape() {
        let (home, _, outside) = confinement_fixture();
        let sneaky = home
            .path()
            .join(".claude")
            .join("projects")
            .join("E--p")
            .join("..")
            .join("..")
            .join("..")
            .join(outside.file_name().unwrap());
        assert!(
            std::fs::canonicalize(&sneaky).is_ok(),
            "fixture sanity: the sneaky path must actually resolve to the outside file"
        );
        assert!(
            check_transcript_confinement(sneaky.to_str().unwrap(), home.path()).is_err(),
            "a '..' path that resolves outside projects must be rejected"
        );
    }

    #[test]
    fn transcript_confinement_rejects_nonexistent_paths() {
        let (home, _, _) = confinement_fixture();
        let ghost = home
            .path()
            .join(".claude")
            .join("projects")
            .join("nope")
            .join("ghost.jsonl");
        assert!(
            check_transcript_confinement(ghost.to_str().unwrap(), home.path()).is_err(),
            "a transcript that does not exist cannot be archived and must be refused"
        );
    }

    // --- Archive folder spelling and run token ---

    #[test]
    fn archive_dir_becomes_absolute_and_loses_dot_segments() {
        let cwd = std::env::current_dir().unwrap();
        let got = absolute_archive_dir(std::path::Path::new("a/./b/../c")).unwrap();
        assert!(got.is_absolute());
        assert_eq!(got, cwd.join("a").join("c"));
        let up = absolute_archive_dir(std::path::Path::new("../x")).unwrap();
        assert_eq!(up, cwd.parent().unwrap().join("x"));
    }

    #[test]
    fn archive_run_token_carries_the_process_id() {
        let t = archive_run_token();
        let (secs, pid) = t.split_once('-').expect("seconds-pid");
        assert!(secs.parse::<u64>().is_ok(), "{t}");
        assert_eq!(pid, std::process::id().to_string());
    }

    // --- Finding 7 tests: associate result lines ---

    #[test]
    fn associate_result_shows_backup_dir_when_set() {
        let r = awt_core::report::Report {
            run_id: "x".into(),
            applied: vec![],
            backup_dir: "/tmp/backup/x".into(),
            verify: None,
            warnings: Vec::new(),
        };
        let lines = associate_result_lines(&r, false, "E:/B/.claude-sessions");
        assert!(
            lines.iter().any(|l| l.contains("/tmp/backup/x")),
            "backup dir must appear in output lines"
        );
    }

    #[test]
    fn associate_result_shows_export_loc_when_no_backup() {
        let r = awt_core::report::Report {
            run_id: "x".into(),
            applied: vec![],
            backup_dir: String::new(),
            verify: None,
            warnings: Vec::new(),
        };
        let lines = associate_result_lines(&r, true, "E:/B/.claude-sessions");
        assert!(
            lines.iter().any(|l| l.contains("E:/B/.claude-sessions")),
            "export location must appear in output lines when backup_dir is empty"
        );
    }

    #[test]
    fn associate_result_omits_location_when_export_false_and_no_backup() {
        let r = awt_core::report::Report {
            run_id: "x".into(),
            applied: vec![],
            backup_dir: String::new(),
            verify: None,
            warnings: Vec::new(),
        };
        let lines = associate_result_lines(&r, false, "E:/B/.claude-sessions");
        assert_eq!(
            lines.len(),
            1,
            "no location line when neither backup nor export"
        );
    }
}
