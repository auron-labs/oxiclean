# Local changes

What this fork keeps over croaky-fx/oxiclean, and how to treat upstream changes to it. Upstream's implementation may replace a local one when the entry's check still passes.

## Module layout

Each concern has one owner (AGENTS.md layout and reuse map); `src/clean.rs`, `src/dev.rs` and `src/utils.rs` do not exist.

- Paths: `src/`, `AGENTS.md`
- Check: `test ! -e src/clean.rs && test ! -e src/dev.rs && test ! -e src/utils.rs && mise exec -- cargo test --locked`
- Upstream changes: port behaviour and tests into the owner: `clean.rs` to `src/system/`; `dev.rs` to `src/dev/`; `utils.rs` to `output`, `exec`, `process`, `removal`, `roots`, `mounts`; CLI and summary code in `main.rs` to `cli.rs` and `report.rs`. Upstream's `src/*/tests.rs` become inline tests. Do not adopt upstream's file layout or add a second helper for something in the reuse map; same-named files (`roots.rs`, `mounts.rs`) differ. A new capability gets its own module.

## CLI crate and selection

The CLI is built on `usage-rs` with completions for bash, zsh, fish, elvish, nu and PowerShell. `--all` never implies `--dev`, `--docker`, `--trim` or projects. `--full` selects everything except projects, implies `--deep`, never `--yes`. `--skip` only subtracts: operation names need `--all` or `--full`, and tool names also work with `--dev`. `--quiet` also hides the DRY RUN warning.

- Paths: `src/cli.rs`, `src/main.rs`
- Check: `mise exec -- cargo test -- cli::tests test_generate_completion test_full_dry_run test_all_dry_run`
- Upstream changes: declare new flags with `usage-rs`, each with a description; do not add `clap` or `clap_complete`. Take new operations and flags, keeping them out of `--all` if they are opt-in here.

## Confirmations and JSON output

`--json` prints exactly one JSON object on stdout, with no banner, colour, helper output or prompt, errors included. It declines every confirmation unless `--yes` is given. `--update` rejects `--json`. `--yes` never turns on deep steps.

- Paths: `src/output.rs`, `src/report.rs`, `src/cli.rs`
- Check: `mise exec -- cargo test -- json should_deep`
- Upstream changes: take new output only if it stays off stdout in JSON mode or is part of the object.

## Destructive roots

A cache root taken from the environment or a tool is used only if it is an owned, plainly scoped directory; system trees and unsafe or relative values are refused without falling back to another location. One unsafe root rejects its whole set. Privileged and owner commands are not run against unvalidated roots.

- Paths: `src/roots.rs`, `src/dev/scope.rs`, `src/dev/paths.rs`
- Check: `mise exec -- cargo test -- roots:: dev::scope dev::paths invalid unsafe`
- Upstream changes: take stricter validation; never widen accepted roots.

## Command resolution

Privileged, system and safety-gate commands resolve only from trusted system directories. Developer tools resolve from the caller's `PATH`, ignoring empty and relative entries, with a timeout and process-group kill. An unresolved, failing or unreadable probe means the step is skipped, never guessed.

- Paths: `src/exec.rs`, `src/dev/`
- Check: `mise exec -- cargo test -- exec:: probe shim`
- Upstream changes: take hardening; reject anything that lets a user `PATH` entry choose a privileged command.

## Measured deletion and cleanup limits

Deletion does not follow symlinks, skips entries or roots replaced since the scan, and reports only bytes actually removed; a failed delete is never reported as success. Apport cleanup removes only report files; trash honours `XDG_DATA_HOME` and still cleans the legacy location; the Flatpak `/var/tmp` sweep is limited to top-level `flatpak-cache-*` entries.

- Paths: `src/removal.rs`, `src/dev/scope.rs`, `src/system/`
- Check: `mise exec -- cargo test -- removal:: measured coredumps trash apps::`
- Upstream changes: port deletion and accounting fixes onto these primitives; never widen what a cleanup removes.

## Busy-process guards

Caches and releases in use by a running tool or browser are left alone, and an unreadable process state counts as in use. Non-dumpable processes (`systemd --user`, `ssh-agent`) do not block every path-scoped cleanup.

- Paths: `src/process.rs`, `src/dev/`, `src/system/user_cache.rs`
- Check: `mise exec -- cargo test -- process:: busy running idle`
- Upstream changes: take new guards; do not drop or weaken existing ones.

## Development caches and deep gating

`--dev` covers the tools listed in the README, including superseded Codex, T3 and Claude releases, stale Codex logs, OpenCode snapshots, `mise prune`, pnpm and aube store prune and old Bun package versions; pnpm and aube stores are never deleted by hand. Removals that cost a redownload or rebuild need `--deep` (pip, Bun, Yarn, Corepack, Gradle dependencies, Cargo, OpenCode provider cache, pinned Rust toolchains). Installed binaries, virtualenvs and model weights are kept. The Gradle build cache is cleaned without `--deep`. `--cache` does not remove anything `--dev` manages, or entries changed recently (3 days, 24 hours with `--deep`).

- Paths: `src/dev/`, `src/system/user_cache.rs`
- Check: `mise exec -- cargo test -- deep dev:: user_cache test_cache_keeps`
- Upstream changes: take new tools, new protections and stricter gating; never make a shallow run remove something gated or kept here. Where both clean the same tool, keep the behaviour here and port only the missing fixes.

## Project artifact cleanup

`--projects-root DIR` removes only recognized, stale, rebuildable artifacts of marker-identified projects, plus idle merged clean linked worktrees and old Laravel logs. Uncertain candidates are preserved, deletion is revalidated, it never escalates, and an incomplete scan exits with failure. It does not run `cargo-sweep`.

- Paths: `src/projects/`, `CONTEXT.md`
- Check: `mise exec -- cargo test -- projects`
- Upstream changes: apply shared safety fixes; do not replace this with another project cleaner.

## Docker cleanup

`--docker` is opt-in and confirmed: stopped containers, unused networks, dangling images and images older than 30 days (all unused with `--deep`), build cache, and all unused volumes. An implicit remote daemon is skipped.

- Paths: `src/docker.rs`, `tests/docker_test.rs`
- Check: `mise exec -- cargo test -- docker` and `mise exec -- cargo test --test docker_test`
- Upstream changes: keep this behaviour; port fixes only.

## Temporary files

`--tmp` removes stale files and empty directories natively: `/tmp` and orphaned `~/.tmpXXXXXX` after 24 hours, `/var/tmp` after 3 days (24 hours with `--deep`). Recent access or modification, sockets, symlink targets and replaced entries are preserved. The `~/.tmpXXXXXX` sweep also runs when root has another user's `HOME`.

- Paths: `src/tmp.rs`
- Check: `mise exec -- cargo test -- tmp`
- Upstream changes: keep this implementation; take fixes that only narrow what is removed.

## Self-update and installer

`--update` refuses package-manager-owned installs (failing closed when the query errors), installs only a downloaded ELF that reports exactly the expected version, stages privately, checks the target directory's ownership, and replaces atomically. `install.sh` resolves `install`, `sudo` and `doas` only from trusted directories, rejects an unknown `OXICLEAN_LIBC` or architecture, and installs only an ELF that runs.

- Paths: `src/update.rs`, `install.sh`, `tests/install_test.sh`
- Check: `mise exec -- cargo test -- update::` and `sh tests/install_test.sh`
- Upstream changes: port transport, timeout, replacement and installer hardening into these; keep trusted resolution.

## Release signatures

Fork releases are not signed for now: `--update` and `install.sh` do not require a signature. Upstream's key cannot verify fork releases.

- Paths: `src/update.rs`, `install.sh`, `.goreleaser.yaml`
- Check: `test ! -e minisign.pub && sh tests/install_test.sh`
- Upstream changes: never take upstream's public key or a signature requirement that fork releases cannot meet. Skip upstream signing, signature checks and signed release notes; port unrelated hardening they carry.

## Release pipeline

release-please, via `auron-labs/release-actions`, versions `Cargo.toml`, `Cargo.lock` and `PKGBUILD` and tags; GoReleaser publishes four bare binaries named `oxiclean-<x86_64|aarch64>-linux-<gnu|musl>`, each checked for architecture, libc and version. `install.sh` and `--update` depend on these names.

- Paths: `.github/workflows/release.yml`, `.goreleaser.yaml`, `release-please-config.json`, `.release-please-manifest.json`, `tests/release_*.sh`, `PKGBUILD`
- Check: `sh tests/release_workflow_test.sh`
- Upstream changes: skip upstream release workflow, release scripts, `RELEASING.md` and version-bump changes. Never bump the version by hand.

## Repository identity and documentation

Downloads, updates, packaging, issues and package metadata point at `auron-labs/oxiclean`; upstream is credited in the README, changelog, PKGBUILD and `authors`. The README is the fork's short user guide; there is no `DETAILS.md`. release-please owns `CHANGELOG.md`. `AGENTS.md` describes the fork's layout.

- Paths: `Cargo.toml`, `PKGBUILD`, `README.md`, `CHANGELOG.md`, `AGENTS.md`, `CONTEXT.md`, `.github/ISSUE_TEMPLATE/`
- Check: `test ! -e DETAILS.md && ! git grep -n 'github.com/croaky-fx' -- src install.sh Cargo.toml PKGBUILD`
- Upstream changes: rewrite incoming upstream URLs; skip changes to upstream's README prose, `DETAILS.md` and `CHANGELOG.md`; `SECURITY.md` is the fork's own; describe taken user-facing behaviour in the README.

## Minimum Rust version and dependencies

The crate builds with Rust 1.91. `rustix`, `which`, `tempfile`, `semver`, `parse-size` and `strum` replace hand-rolled code.

- Paths: `Cargo.toml`, `Cargo.lock`, `deny.toml`, `.github/workflows/ci.yml`, `tests/ci_msrv_test.sh`
- Check: `sh tests/ci_msrv_test.sh`; CI's `msrv` job runs `cargo check --locked` on 1.91
- Upstream changes: do not lower `rust-version`. Take dependency updates, regenerating `Cargo.lock` rather than taking upstream's; do not hand-roll what these crates provide.

## CI, tests and tooling

CI is the fork's `ci.yml` with pinned actions, shell contract tests and a scheduled, host-guarded, digest-pinned distro smoke run. Local tools and hooks come from mise and hk. Clippy runs pedantic with panics, unwraps and printing denied; a finding is fixed, or silenced only by `#[expect(..., reason)]`.

- Paths: `.github/`, `tests/`, `mise.toml`, `hk.pkl`, `clippy.toml`, `Cargo.toml` (`[lints]`), `.shellcheckrc`, `.ls-lint.yml`, `.betterleaks.toml`, `.editorconfig`
- Check: `sh tests/distro-smoke/static_check.sh && sh tests/ci_msrv_test.sh`
- Upstream changes: take tests and test-isolation fixes for behaviour the fork has, adapted to `tests/` and inline modules. Ported code meets the fork's lint policy. Skip upstream workflow, action-bump and Dependabot changes and the CI scripts they run, except dependency and supply-chain checks, which go in a workflow of their own.

## Checks

As run by `.github/workflows/ci.yml` (`msrv` on Rust 1.91, the rest on stable; locally prefix cargo with `mise exec --`):

```sh
cargo check --locked    # Rust 1.91
for script in install.sh tests/*_test.sh tests/distro-smoke/*.sh; do sh -n "$script"; done
sh tests/ci_msrv_test.sh
sh tests/install_test.sh
sh tests/release_workflow_test.sh
sh tests/distro-smoke/static_check.sh
cargo build --locked
cargo test --locked
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo fmt -- --check
```
