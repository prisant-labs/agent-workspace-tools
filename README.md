<a id="readme-top"></a>

# agent-workspace-tools

**A deterministic, offline, Windows-native CLI for the state a coding agent leaves scattered across your machine.**

Move a project folder and `awt` repairs every stale path reference Claude Code leaves behind in
`~/.claude` - transcripts, history, per-project settings, plugin state - so `--resume` and your
per-project config keep working. Plus tooling to inventory, archive, and re-associate that state.
No LLM, no network, backup-before-write, verify-after, single-command rollback.

[**What it is**](#-what-it-is) &nbsp;·&nbsp; [**Quick start**](#-quick-start) &nbsp;·&nbsp; [**Commands**](#-what-awt-does) &nbsp;·&nbsp; [**Safety**](#-safety-model) &nbsp;·&nbsp; [**Status**](#-status-and-roadmap) &nbsp;·&nbsp; [**Docs**](#-documentation)

[![CI](https://github.com/prisant-labs/agent-workspace-tools/actions/workflows/ci.yml/badge.svg)](https://github.com/prisant-labs/agent-workspace-tools/actions/workflows/ci.yml)
![Status](https://img.shields.io/badge/status-pre--release-orange?style=flat-square)
![Platform](https://img.shields.io/badge/platform-Windows-0078D6?style=flat-square)
![Rust](https://img.shields.io/badge/Rust-stable-b7410e?style=flat-square)
![Network](https://img.shields.io/badge/network-zero-brightgreen?style=flat-square)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](LICENSE)

> ⚠️ **Pre-release, in active development.** v1.0 is feature-complete but **not yet tagged**.
> The [safety closeout](docs/internal/release-plans/plan_v1.0.0/S-04_safety-closeout/spec.md)
> that an adversarial audit opened on 2026-07-30 **completed on 2026-07-31**: every finding
> closed test-first, and an adversarial acceptance run passed on real data (fresh scratch
> copy, hostile matrix, byte-identical rollback). A repeat passed on 2026-11-04, after the
> argument parser and the rollback engine changed. The repeat found that `awt archive`
> copied less than it promised (AR-09, the archive scope defect). The fix is merged, and an archive
> rerun on the merged build passed on 2026-11-05. AR-10 (a project folder with no readable transcript
> could not be moved) is fixed too, and its acceptance run passed. The tag now waits on a
> repeat of the rollback acceptance steps, the maintainer's spec sign-off and a fixture-history
> decision.
>
> Because `awt` edits Claude Code state under `~/.claude`, read the
> [quickstart](docs/quickstart.md) and the [FAQ](docs/faq.md), and **always run it against a copy
> of `~/.claude` first** - `scripts/new-scratch-home.ps1` makes one.

---

## 🧭 What it is

**A cohesive suite over one shared model of the state a coding agent accumulates about your projects - of which "move a project" is the first capability.**

Moving a project folder is easy. The hard part is everything Claude Code stores *about* the
project outside the folder, all keyed to the project's old absolute path. After a move, Claude
Code no longer recognizes the project: session resume fails, per-project history is gone, and
saved settings orphan. That state is spread across several files in `~/.claude` and is not easy
to find or fix by hand. On top of that, Claude Code silently auto-deletes transcripts after 30
days - no warning, no recovery.

`awt` handles both: it relocates a project and provably migrates all of its Claude state, and it
gives you the tools to see and protect that state before the 30-day cliff takes it.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## ⚡ Quick start

Install from source (Rust stable + cargo required):

```bash
cargo install --path crates/awt-cli
# or, without installing:
cargo build --release   # -> target/release/awt
```

Then, safest path first - practice against a **copy** of your Claude home:

```powershell
.\scripts\new-scratch-home.ps1 -Destination "C:\Temp\claude-copy"      # copies BOTH halves of the home

awt list   --home "C:\Temp\claude-copy"                      # see every project Claude has state for
awt doctor --home "C:\Temp\claude-copy"                      # find stale path references
awt plan   --home "C:\Temp\claude-copy" --src "E:\old" --dst "E:\new"  # dry run, writes nothing
awt apply  --home "C:\Temp\claude-copy" --src "E:\old" --dst "E:\new" --backup-root "C:\Temp\bk"
awt verify --home "C:\Temp\claude-copy" --src "E:\old" --dst "E:\new"
```

`--home` redirects the Claude state only. `apply` still performs a real folder move of `--src`,
so use a throwaway folder while practicing.

> 📖 Full first-run walkthrough: [`docs/quickstart.md`](docs/quickstart.md). Exit codes and recovery: [`docs/troubleshooting.md`](docs/troubleshooting.md).

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## 🧰 What awt does

| Command | What it does |
|---|---|
| `awt doctor` | Scan your whole Claude install for stale path references across all projects |
| `awt scan` | Show all Claude state that exists for one specific project |
| `awt plan` | Show exactly what a move would change - a dry run that writes nothing |
| `awt apply` | Move a project and migrate all state: backup first, count-check every edit, verify, auto-rollback on failure |
| `awt verify` | Independently confirm a completed migration is correct |
| `awt rollback` | Restore from a backup snapshot, then prove each file is byte-identical to pre-migration |
| `awt list` | Inventory every project Claude has state for - session counts, sizes, and transcript ages (so the 30-day cliff is visible) |
| `awt archive` | Copy transcripts, subagent transcripts, tool results and session artifacts to a durable folder before auto-delete removes them; incremental, content-hash deduplicated. Files it cannot read are reported, not fatal |
| `awt associate` | Re-link a deprecated project's history to a replacement path, even when the old folder is gone |
| `awt repair` | Fix state that is damaged rather than stale - currently history entries with a corrupted drive letter. Dry run by default; repairs only where the answer is unambiguous |

**The archive hook.** `awt archive --install-hook --archive-dir <path>` registers a `SessionEnd` hook with a
60-second timeout. Claude Code gives that event 1.5 seconds by default. If you installed the hook
with an earlier build, run the same command again to add the timeout. See
[the command reference](docs/reference/commands.md#awt-archive).

Every `apply` and `rollback` also writes an always-on machine-readable record (`report.json` /
`rollback-report.json`) beside the backup. Add `--json` to any command for machine-readable output.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## 🛡️ Safety model

**`awt` refuses to guess, and it never writes without a way back.**

- **Probe before write.** Every store is checked for a recognized format first; an unknown shape
  is a hard abort before anything changes (exit 4).
- **Backup before write.** A sha256 snapshot of every file the run will touch is taken first.
- **Count-checked edits.** Every text replacement is boundary-anchored; if the live count differs
  from the planned count, the write is refused.
- **Verify after write.** An independent pass re-reads the result from disk; any failed
  postcondition triggers automatic rollback from the snapshot.
- **Verifiable revert.** `rollback` re-hashes every restored file against the snapshot and proves
  byte-identity (exit 3 on any mismatch). It refuses (exit 2) when a file changed since the run,
  because restoring it would delete what is newer.
- **Fail closed.** Destination exists, git-worktree source, cross-volume move, an IDE lock file,
  or an ambiguous history each stop the run with a plain-language message and a documented exit
  code - never a silent surprise.
- **Exit your sessions first, because `awt` cannot see them all.** The live-session guard only
  finds IDE lock files under `~/.claude/ide/`. A Claude Code session in a plain terminal writes
  none, so the guard will not refuse while one is running. Exit every session running in the
  source folder before `apply` or `associate`, and do not run `awt` from inside one. A guard that
  sees terminal sessions is planned for v1.0.1.
- **Deterministic and offline.** Zero LLM and zero network calls in the migration path, enforced
  by a dependency-guard test.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## 🗺️ Status and roadmap

| Release | Contents | Status |
|---|---|---|
| v0.1.0 | `awt doctor` and `awt scan` - read-only | Internal milestone (not tagged) |
| **v1.0.0** | Full CLI: mover (`plan`/`apply`/`verify`/`rollback`) plus `list`, `archive`, `associate`, `repair` | **Feature-complete; safety closeout done.** Happy-path acceptance passed 2026-07-30; the adversarial audit's closeout completed 2026-07-31 with a passing adversarial acceptance run, repeated 2026-11-04. The AR-09 (archive scope defect) fix is merged, and an archive rerun on the merged build passed 2026-11-05. AR-10 (a project folder with no readable transcript could not be moved) is fixed, and its acceptance run passed 2026-11-05. The tag waits on the maintainer spec sign-off and the fixture-history (D10) decision. |
| v1.x (parked) | Cross-volume move; Codex and Gemini adapters | Behind the existing adapter boundary; promotable when scheduled |
| v2.0.0 | Tauri 2 + React GUI over the identical core | Deferred; security and native-parity baselines first |

Full program plan: [`docs/ROADMAP.md`](docs/ROADMAP.md). How the system works (architecture):
[`docs/DESIGN.md`](docs/DESIGN.md).

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## 📚 Documentation

| Doc | For whom | Read when |
|---|---|---|
| [`docs/quickstart.md`](docs/quickstart.md) | Everyone | Your first run, safest path first |
| [`docs/faq.md`](docs/faq.md) | Everyone | Is it safe, what does it change, what if something breaks |
| [`docs/recipes.md`](docs/recipes.md) | Everyone | "I have situation X, what do I run?" |
| [`docs/reference/commands.md`](docs/reference/commands.md) | Everyone | Per-command reference: flags, behavior, exit codes |
| [`docs/troubleshooting.md`](docs/troubleshooting.md) | Everyone | What an exit code means and how to recover |
| [`docs/glossary.md`](docs/glossary.md) | Everyone | Decoding the vocabulary used across these docs |
| [`docs/DESIGN.md`](docs/DESIGN.md) | Engineers | Architecture: store model, safety rules, CLI surface |
| [`docs/reference/claude-data-model.md`](docs/reference/claude-data-model.md) | Engineers | How Claude Code stores project state |
| [`docs/acceptance-run.md`](docs/acceptance-run.md) | Maintainers | The manual acceptance run before a tag |
| [`docs/ROADMAP.md`](docs/ROADMAP.md) | Maintainers | Program plan for v1 and v2 |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | Contributors | Build, test, conventions, PR flow |
| [`docs/index.md`](docs/index.md) | Everyone | The full documentation index |

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## 🤝 Contributing

Rust stable and cargo are required. Build and test with `cargo test --workspace`; see
[`CONTRIBUTING.md`](CONTRIBUTING.md) for the full lint gates, the non-negotiable conventions
(offline, deterministic, no em-dashes, fixtures sanitized once), and the PR flow. Read
[`AGENTS.md`](AGENTS.md) before any agentic work on this repo.

<p align="right">(<a href="#readme-top">back to top</a>)</p>

## 📄 License

MIT. See [`LICENSE`](LICENSE).

<p align="right">(<a href="#readme-top">back to top</a>)</p>
