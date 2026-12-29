# Troubleshooting

What each exit code means, what the tool is telling you, and what to do next. Every `awt`
command returns a script-friendly exit code. The guards refuse loudly and write nothing
rather than guess.

## Exit codes

| Code | Meaning | Typical cause |
|------|---------|---------------|
| 0 | Success | The command completed; for `apply`, changes were made and verified |
| 1 | I/O error | A file could not be read or written (permissions, a missing path) |
| 2 | Guard refusal - nothing was written | A safety guard fired before any change |
| 3 | Verification failed | A post-apply or post-rollback check did not hold |
| 4 | Unrecognized format | A store did not match a known shape; the tool refused to touch it |

Codes 2, 3, and 4 are distinct on purpose: a script can tell a refusal (2) from a bad
write (3) from a shape the tool would not touch at all (4). Code 1 is the catch-all I/O
error and never collides with a refusal.

## Guard refusals (exit 2)

Each of these stops the run before any change is made and tells you what to do.

- **Destination exists.** The destination folder (or a `~/.claude.json` key for it)
  already exists. Choose a destination that does not exist, or resolve the collision.
- **Source folder not found.** "source folder not found: ... A move needs an existing source
  directory; check the path, or use 'awt associate' to re-home history whose folder is gone."
  A move requires the source to exist as a directory at plan time, and to still exist at apply
  time. If you are re-running a move that already completed, you will see the
  destination-exists refusal instead - that one means "already done". A path that never
  existed means a typo; a folder that is genuinely gone is `awt associate`'s job.
- **Nested projects under the source.** "refusing to move ...: N nested project(s) with
  their own Claude state live under it". Moving the parent would break every child's
  path-keyed state, so the tool refuses. Move the nested project(s) to their own location
  first, then move the parent. (A `--recursive` flag existed in pre-release builds; it was
  removed because it only silenced this warning without actually moving anything.)
- **Reparse point (junction or symlink) inside the tree.** A move refuses when the
  project-state directory contains a junction or symlink: following it could let the
  snapshot or a later delete escape the tree, and not following it means the backup covers
  less than the directory appears to hold. Remove or relocate the link, then re-run.
  (`archive` handles links differently: it skips them and archives everything else, because
  a protective sweep across all projects should not abort on one link.)
- **Worktree source.** The source's `.git` is a file, not a directory, so it is a git
  worktree; moving it would break its linkage. Move the real repository, or pass `--force`
  if you understand the consequences.
- **Cross-volume move.** "cross-volume move refused: source ... is on a different volume
  from destination ... Cross-volume moves are not supported in v1.0 (spec AC-2, deferred).
  Move within the same volume instead." v1.0 moves are same-volume renames; cross-volume
  copy-verify-delete is a v1.x feature.
- **Live IDE lock.** "live IDE lock detected - a running Claude Code CLI may be editing your
  Claude state. Lock(s): .... Close the running CLI first, or pass --force to proceed anyway."
  Editing state a running session also holds can conflict. The guard fires on any `*.lock` file
  under `~/.claude/ide/`, whichever project that editor has open. Close the editor session, or
  pass `--force` (which proceeds with a warning). **No refusal does not mean no session is
  running.** A session in a plain terminal writes no lock file, so the guard cannot see it. See
  [the old folder came back](#the-old-folder-came-back-after-a-move).
- **Ambiguous history.** "the project dir ... could belong to more than one live path
  (...). The tool will not guess which path is correct - resolve this manually. The
  --attribute resolver is planned for v1.x." Two or more still-existing paths are recorded
  for the same transcript history (a rename plus a surviving clone). The tool refuses
  rather than attribute the history to the wrong project. Resolving this automatically via
  an `--attribute fork|base|both` flag is planned for v1.x.

## The old folder came back after a move

**A Claude Code session was probably still running in the source folder.** The live-session
guard only sees IDE lock files, so a session in a plain terminal passes it, and the move reports
success. The session then keeps writing under the old path. It recreates the old `projects/`
folder, adds `history.jsonl` lines, and restores the old `~/.claude.json` key when it exits.

No data is lost, because the moved state is intact. The leftovers are stale entries. A second
`associate` to finish the job refuses with exit 2, because the destination is already live.
Avoid this by exiting every session in the source folder first, and by not running `awt` from
inside one. A guard that sees terminal sessions is planned for v1.0.1.

## Re-running `apply` is idempotent (by refusal)

Running `apply` a second time on an already-migrated project makes no changes and refuses
with the destination-exists guard (exit 2). That refusal is the idempotency signal: the
destination already holds the migrated state. A script that loops `apply` should treat exit
2 with a destination-exists message as "already done", not as a failure. (This is the S-01
AC-19 contract.)

## A transcript has a broken line (exit 4)

`plan` names the transcript and the line that is not valid JSON. A crash can truncate a last line, for
example. Verification requires every line to parse, so `apply` could only fail. Repair or remove that
line, then re-run.

## A warning says a folder was left where it is

A folder under `~/.claude/projects/` has this project's encoded name, but something ties it to another
path. Encoded names collide: `a-b`, `a.b`, `a\b` and `a_b` all encode alike. The move goes ahead, and
that folder stays with its owner. If the folder really is this project's, move or merge it by hand.

## Verification failed (exit 3)

`verify`, and `apply`'s built-in post-apply verification, return 3 when any postcondition
does not hold (the dir is not at the new path, a `cwd` was not rewritten, an old reference
remains where none should, JSON did not parse, or a line count changed). Read the per-check
`FAIL` lines to see which postcondition failed, then inspect that store. `apply` with
auto-rollback on (the default) will have already restored the pre-migration state.

## Unrecognized format (exit 4)

The tool found a store it does not recognize - for example a `~/.claude.json` that does not
parse, or whose `projects` value is not an object. It refuses to touch it rather than guess.
This usually means Claude Code changed its on-disk format. Do not force the run; report the
format so an adapter can be updated.

## Rollback refused because files changed since the run (exit 2)

Rollback restores whole files from the backup. If you used Claude Code after the move, that would
delete the newer messages, so it refuses and changes nothing. `history.jsonl` and `.claude.json`
are shared by all projects, so work in another project triggers this too.

To go back and keep the newer content, move the project back with
`awt apply --src <new> --dst <old>`. After `associate` or `repair`, there is no such command. The
message then names the backup folder, which holds the files as they were before the run.

## The report artifacts

Every `apply` and `rollback` leaves a machine-readable record, always, even without
`--json`. The record sits beside the sha256 backup snapshot, so "what happened" and "the
bytes to undo it" live in the same place.

- **`apply`** writes `<backup-dir>/report.json`: the run id, every action taken and its
  count, the backup location, and the verification result. Pass `--json` to also print it
  to stdout for scripting.
- **`rollback`** writes `<manifest-dir>/rollback-report.json`: the run id and a per-file
  proof that each restored file is byte-identical to its pre-migration original (a
  verifiable revert). If any file does not match, the rollback fails with exit 3. Pass
  `--json` to print it to stdout.

## `awt repair` reports things it will not repair

That is the command working correctly, not failing. `repair --drive-letter` fixes a damaged
`history.jsonl` entry only when exactly one existing drive makes the corrected path resolve. Two
other outcomes are reported rather than acted on:

- **Not repairable** - no existing drive makes the path resolve, so there is nothing to repair
  *to*. The folder is gone as well as the reference being damaged.
- **Refused as ambiguous** - more than one drive would resolve, so choosing one would be guessing.
  The competing candidates are named.

Both are listed with their line counts so you can see exactly what was skipped and why. The exit
code is still 0: declining to repair is a correct outcome, not an error.

## Where the backup lives

`apply` takes a full sha256 snapshot of every file it will modify before the first write,
under `<backup-root>/awt-<run-id>/` (the backup root defaults to the system temp dir; set it
with `--backup-root`). To undo an apply, run
`awt rollback --report <backup-root>/awt-<run-id>/manifest.json`. Do this before you use Claude
Code again, because rollback refuses once the files have changed.
