# AGENTS.md

## Project Overview

OxiClean is a single-binary Rust 2021 Linux CLI for cleaning distro/package-manager caches, dev-tool caches, logs, trash, crash dumps, and self-updating prebuilt installs.

## Source Of Truth

- CLI package, dependencies, release profile: `Cargo.toml` and `Cargo.lock`.
- CI gate: `.github/workflows/ci.yml` runs build, test, clippy, and rustfmt.
- Release targets: `.goreleaser.yaml` builds `x86_64`/`aarch64` for GNU and musl with `cargo zigbuild`.
- User-facing behavior and support matrix: `README.md`.
- Arch packaging: `PKGBUILD`; keep its `pkgver` aligned with `Cargo.toml` releases.
- Installer behavior: `install.sh` downloads GitHub release assets named `oxiclean-<arch>-linux-<libc>`.

## Commands

| Purpose | Command | When to run |
|---|---|---|
| Build debug binary | `mise exec -- cargo build` | After Rust changes |
| Build release binary | `mise exec -- cargo build --release` | Before packaging/release-impacting changes |
| Run all tests | `mise exec -- cargo test` | Before final handoff when practical |
| Run one test by name | `mise exec -- cargo test test_help_flag` | Focused iteration |
| Run integration test file | `mise exec -- cargo test --test cli_test` | CLI behavior changes |
| Lint | `mise exec -- cargo clippy --locked --all-targets --all-features -- -D warnings` | Match CI |
| Format check | `mise exec -- cargo fmt -- --check` | Match CI |
| Apply formatting | `mise exec -- cargo fmt` | Before handoff if formatting changed |

## Repository Layout

- `src/main.rs` parses, runs the selected operations in order through one `match`, and exits; it holds no policy.
- `src/cli.rs` owns the clap `Cli`, the `Op` enum (every operation once: name, `in_all`, `needs_privileges`), `Selection` (resolved operations, the projects root, the `--keep` and `--skip` lists), and `RunOptions` (`dry_run`, `deep`, `yes`, `explicit`) that every operation entry point takes.
- `src/keep.rs` owns `--keep` and `OXICLEAN_KEEP`: parsing the list and what each entry comes to for a cache directory. `cli.rs` reads and validates it; `system/user_cache.rs` adds its names to the protected ones.
- `src/skip.rs` owns `--skip` and `OXICLEAN_SKIP`: the names (operations from `Op`, tool groups from `dev::tool_names`), which flags give each something to do, and the unknown-name error. A new tool or operation also goes in the `--skip` choices in `cli.rs`.
- `src/doctor.rs` owns `--doctor`: it gathers what a run would find and renders it as text or JSON, changing nothing and starting only `update::managed_by`'s queries. A program a cleanup starts goes in its tool lists, and a variable that moves a `--dev` cache in `dev::MOVABLE_CACHES`; tests there check both.
- `src/report.rs` owns the system header, totals block, the single `--json` object and `--json` error objects (all via `serde_json`).
- `src/detect.rs` detects distro family, AUR helpers, disk type, and read-only roots, and bundles them as `SystemInfo` (mount facts come from `mounts`).
- `src/mounts.rs` owns the one `/proc/self/mountinfo` parser (`MountTable`: covering mount, writability, nested mounts, octal-unescaped mount points).
- `src/system/` contains system cleanup operations, one file per section: `packages.rs` (package cache and orphans per distro, portage helpers), `nix.rs`, `aur.rs`, `user_cache.rs`, `apps.rs` (Flatpak, Snap), `journal.rs`, `trash.rs`, `coredumps.rs`, `trim.rs`. `mod.rs` re-exports the entry points `main.rs` calls (each takes `RunOptions` and owns its "not installed" skip line, printed only when `opts.explicit`) and owns the shared privileged-delete helpers. Many functions are safety-sensitive and unit-tested inline.
- `src/dev/` owns opt-in `--dev` cache scanning/cleaning and its safety rules. `mod.rs` holds the `Tool` descriptor (resolver, note, `--deep` gate, busy-process guard, scan/clean `Kind`), the `TOOLS` table in display order, the summary and `run`; `scope.rs` the shared root validation, sizing, measured removal and scope-checked owner-command runner; `paths.rs` the env → tool probe → default resolver; `node.rs`, `python.rs`, `nuget.rs`, `releases.rs`, `agents.rs`, `maven.rs` and `tools.rs` define the tools. A new tool is one `Tool` static (its `skip_name` groups it for `--skip`) plus an entry in `TOOLS`. `dev::protected_user_cache_paths()` lists every cache location `--dev` manages.
- `src/projects/` owns `--projects-root` cleanup: `mod.rs` (report types, `run`), `family.rs` (`ArtifactFamily`: names, manifests, generated-shape guards), `discovery.rs`, `evaluate.rs` (the safety checks shared by evaluation and final revalidation), `activity.rs`, `git.rs`, `inspect.rs` (no-follow fs reads that return `CandidateReason`), `render.rs` (human report).
- `src/update.rs` owns `oxiclean --update`; it must not overwrite package-manager-owned installs.
- `src/output.rs` owns quiet/JSON/verbose mode (JSON overrides verbose in `output::init`), status lines, banner, `confirm`, and `format_size`.
- `src/exec.rs` owns command execution: trusted-directory resolution with a hardened `PATH`, captured stderr, user-`PATH` tools with timeout and process-group kill (`run_user_command` exposes the exit code), `Privilege`, and elevation. `main` records the escalator once with `exec::set_privilege(exec::find_privilege())`; everything else calls `exec::elevated*` and reads `exec::privilege()`.
- `src/process.rs` answers "is this program running" from `/proc`, scoped to the invoking user.
- `src/removal.rs` owns `dir_size`, `rm_contents`, `MeasuredContents`, the shared `FileIdentity`/`FileStamp` change-detection types, and `is_stale` (age against a threshold, a future timestamp never stale).
- `src/roots.rs` owns home/XDG resolution, the effective uid, user-cache-root validation, and the protected-path policy (`is_protected_system_path` for cache roots, `is_protected_projects_root` for projects roots; one shared system-tree list and one `lib*` tree rule).
- `tests/cli_test.rs` runs the compiled binary through Cargo's `CARGO_BIN_EXE_oxiclean` integration-test path. `tests/common/fixtures.rs` holds the fixtures shared by the integration tests and, through `#[path]`, by `src/test_support.rs`.

## Safety-Critical Behavior

- Prefer `--dry-run` examples and tests; do not run real cleanup commands like `oxiclean --all`, `--full`, `--dev`, `--deep`, `--trim`, or `--update` as verification unless explicitly requested.
- `--all` must not imply `--dev` or `--trim`; this invariant is encoded in `Selection::resolve` tests.
- `--full` selects every operation except projects (which need `--projects-root`) and implies `--deep`, never `--yes`.
- `--skip` is only valid with `--all`, for operations where `Op::in_all()`, or with `--full`; `Selection::resolve` enforces it.
- `--json` declines every confirmation unless `--yes` is given (`output::confirm` returns false); `--deep` still gates deep steps.
- JSON mode must print exactly one JSON object on stdout: no banner, colors, helper output, or prompts.
- Quiet mode hides info/banner chatter but still prints action results; verbose mode restores helper output except JSON mode must own stdout.
- Dev-cache cleanup must not delete installed binaries, virtualenvs, pnpm stores by hand, model weights, or caches that require redownload unless gated by `--deep`.
- Self-update must verify a real ELF, expected version, libc-compatible execution, and package-manager ownership before replacing the binary atomically.

## Reuse Map

Look here before writing a helper; each capability has one owner.

| Capability | Use |
|---|---|
| Writing to stdout | `output::outln!` / `output::out!` (drop what cannot be written); clippy denies `println!` and `print!` |
| Reporting a failed step (exit status, `--json` `errors`) | `output::error`; `output::warning` for anything that does not fail the run |
| Closing a cleanup with `Freed N` (silent when nothing was freed after a failure) | `output::freed`; `removal::MeasuredContents` reports its own failed removals |
| Effective uid | `roots::effective_uid()` (rustix `geteuid`); never parse `/proc/self/status` |
| PATH lookup | `exec::resolve_user` / `exec::which` (user `PATH`), `exec::resolve_trusted` (trusted dirs); both use the `which` crate and require an executable file |
| Trusted command exit status | `exec::status_trusted`; output via `exec::capture_trusted` (requires success) |
| Privileged command, recorded escalator | `exec::elevated[_quiet]`, `exec::privilege()`; set once in `main`; `exec::elevated_quiet_with_input` for a command that only takes "yes" at a prompt; `exec::elevated_output` when the exit status alone does not answer |
| A listing where "none" and "failed" differ | `exec::list_trusted` |
| User-`PATH` command that may run for minutes | `exec::run_user`, `exec::capture_user_unbounded` (no timeout) |
| Printing text from outside safely | every `output` helper already does; a direct `outln!` uses `output::shown` |
| Age against a threshold | `removal::is_stale`; leaving recently changed entries out of a removal, `MeasuredContents::keep_recent` |
| A mise shim with no active tool version behind it | `exec::is_inactive_mise_shim` |
| Directory-relative no-follow file operations (`openat`/`statat`/`unlinkat`) | rustix (`rustix::fs`), as `tmp.rs` and `update.rs` do |
| Process-group kill, open flags | rustix (`kill_process_group`, `OFlags`), not hand-declared FFI or numeric flags |
| File identity ("is this still the same inode") | `removal::FileIdentity`; with ctime/mode/uid, `removal::FileStamp` |
| Directory size, emptying a directory | `removal::dir_size`, `removal::rm_contents`, `removal::MeasuredContents` (`scan_selected_lenient` when unreadable entries must not block the rest, e.g. `~/.cache`) |
| Home, XDG cache/data | `roots::home_dir`, `roots::xdg_cache_join`, `roots::xdg_data_join`; whole-cache root `roots::user_cache_base[_from_environment]` (relative `XDG_CACHE_HOME` refused); XDG data home `roots::data_home` / `roots::xdg_data_join` (relative `XDG_DATA_HOME` ignored) |
| Privileged delete under a directory / of selected paths (system ops) | `system::elevated_delete_under`, `system::elevated_rm` |
| Parse a human size (`48.1M`, `2.3 MiB`, `1.2GB`) | the `parse-size` crate: `system::BINARY_SIZE` for journalctl/Nix, `parse_size::parse_size` (decimal) for Docker |
| Process running | `process::process_running` |
| Mount table (backing mount, read-only, nested mounts) | `mounts::MountTable`; `removal` already sizes and removes around mounts, `system::elevated_delete_under` leaves such a directory alone |
| Tool cache location (env, then probe, then default) | `dev::paths::locate`, `dev::paths::tool_home` |
| Test fixtures: temp dirs, executable script, fake running tool, test run under a controlled environment | `tempfile::TempDir`, `test_support::{write_executable, busy_process, isolated}` |

## Testing Notes

- The clippy policy is `[lints.clippy]` in `Cargo.toml` with `clippy.toml`. Fix a finding; where the code has to stay, use `#[expect(..., reason = "...")]`, since `#[allow]` is denied.
- Unit tests live inline in `src/*.rs`; integration CLI tests live in `tests/cli_test.rs`.
- Use focused Cargo filters while iterating, for example `mise exec -- cargo test distro_from_str` or `mise exec -- cargo test --test cli_test test_json_output_is_valid_json`.
- CLI integration tests intentionally use safe flags such as `--dry-run`, `--help`, `--version`, and JSON dry-runs.
- README currently documents the expected regression-test coverage; update it when behavior or the notable safety invariants change.

## Release And Packaging Gotchas

- Releases are drafted and tagged by release-please through `auron-labs/release-actions` (`.github/workflows/release.yml`); GoReleaser publishes four assets whose names must stay compatible with `install.sh` and `src/update.rs`.
- Version bumps are release-please's job: it updates `Cargo.toml`, `Cargo.lock`, and `PKGBUILD` (via the `x-release-please-version` marker).
- `PKGBUILD` disables LTO with `options=(!lto)` because `ring`/`rustls` assembly fails under makepkg LTO; do not remove without testing Arch packaging.

## Agent Workspace Notes

- `.opencode/skills/` and `.codex/skills/` are repository-local agent skill assets, not part of the `oxiclean` binary.
- Root `mise.toml` pins development tools; `mise exec -- cargo ...` uses its Rust toolchain.

## Agent skills

### Issue tracker

Issues are tracked as local markdown files under `.scratch/`. See `docs/agents/issue-tracker.md`.

### Triage labels

Triage uses the default five canonical labels unchanged. See `docs/agents/triage-labels.md`.

### Domain docs

Domain docs use the single-context layout: root `CONTEXT.md` plus `docs/adr/`. See `docs/agents/domain.md`.
