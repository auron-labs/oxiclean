# AGENTS.md

## Project Overview

OxiClean is a single-binary Rust 2021 Linux CLI for cleaning distro/package-manager caches, dev-tool caches, logs, trash, crash dumps, and self-updating prebuilt installs.

## Source Of Truth

- CLI package, dependencies, release profile: `Cargo.toml` and `Cargo.lock`.
- CI gate: `.github/workflows/ci.yml` runs build, test, clippy, and rustfmt.
- Release targets: `.github/workflows/release.yml` builds `x86_64`/`aarch64` for GNU and musl.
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
| Lint | `mise exec -- cargo clippy -- -D warnings` | Match CI |
| Format check | `mise exec -- cargo fmt -- --check` | Match CI |
| Apply formatting | `mise exec -- cargo fmt` | Before handoff if formatting changed |

## Repository Layout

- `src/main.rs` parses CLI flags, resolves selected operations, orchestrates output, and owns JSON/quiet/verbose mode setup.
- `src/detect.rs` detects distro family, AUR helpers, privilege helper, disk type, and read-only roots.
- `src/clean.rs` contains system cleanup operations; many functions are safety-sensitive and unit-tested near the bottom of the file.
- `src/dev.rs` owns opt-in `--dev` cache scanning/cleaning and its safety rules.
- `src/update.rs` owns `oxiclean --update`; it must not overwrite package-manager-owned installs.
- `src/utils.rs` centralizes command execution, privilege escalation, captured stderr, output modes, and filesystem helpers.
- `tests/cli_test.rs` runs the compiled binary through Cargo's `CARGO_BIN_EXE_oxiclean` integration-test path.

## Safety-Critical Behavior

- Prefer `--dry-run` examples and tests; do not run real cleanup commands like `oxiclean --all`, `--dev`, `--deep`, `--trim`, or `--update` as verification unless explicitly requested.
- `--all` must not imply `--dev` or `--trim`; this invariant is encoded in `Ops::resolve` tests.
- `--skip` is only valid with `--all` and only for the skippable system operation names in `SKIPPABLE_OPS`.
- JSON mode must print exactly one JSON object on stdout: no banner, colors, helper output, or prompts.
- Quiet mode hides info/banner chatter but still prints action results; verbose mode restores helper output except JSON mode must own stdout.
- Dev-cache cleanup must not delete installed binaries, virtualenvs, pnpm stores by hand, model weights, or caches that require redownload unless gated by `--deep`.
- Self-update must verify a real ELF, expected version, libc-compatible execution, and package-manager ownership before replacing the binary atomically.

## Testing Notes

- Unit tests live inline in `src/*.rs`; integration CLI tests live in `tests/cli_test.rs`.
- Use focused Cargo filters while iterating, for example `mise exec -- cargo test distro_from_str` or `mise exec -- cargo test --test cli_test test_json_output_is_valid_json`.
- CLI integration tests intentionally use safe flags such as `--dry-run`, `--help`, `--version`, and JSON dry-runs.
- README currently documents the expected regression-test coverage; update it when behavior or the notable safety invariants change.

## Release And Packaging Gotchas

- Release tags are `v*`; the workflow publishes four assets whose names must stay compatible with `install.sh` and `src/update.rs`.
- Version bumps need coordinated edits in `Cargo.toml`, `Cargo.lock`, `README.md` examples/badges when applicable, and `PKGBUILD`.
- `PKGBUILD` disables LTO with `options=(!lto)` because `ring`/`rustls` assembly fails under makepkg LTO; do not remove without testing Arch packaging.

## Agent Workspace Notes

- `.opencode/skills/` and `.codex/skills/` are repository-local agent skill assets, not part of the `oxiclean` binary.
- No root `mise.toml` exists currently; `mise exec -- cargo ...` works via the available Rust toolchain and matches the global agent workflow.

## Agent skills

### Issue tracker

Issues are tracked as local markdown files under `.scratch/`. See `docs/agents/issue-tracker.md`.

### Triage labels

Triage uses the default five canonical labels unchanged. See `docs/agents/triage-labels.md`.

### Domain docs

Domain docs use the single-context layout: root `CONTEXT.md` plus `docs/adr/`. See `docs/agents/domain.md`.
