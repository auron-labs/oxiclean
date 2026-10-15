<div align="center">

# ⚡ OxiClean

**Fast Cross-Distribution Linux System Cleaner — Written in Rust**

[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Linux](https://img.shields.io/badge/Platform-Linux-yellow?logo=linux&logoColor=white)](https://kernel.org)
[![AUR](https://img.shields.io/aur/version/oxiclean?logo=archlinux&label=AUR&color=1793D1)](https://aur.archlinux.org/packages/oxiclean)
[![CI](https://github.com/croaky-fx/oxiclean/actions/workflows/ci.yml/badge.svg)](https://github.com/croaky-fx/oxiclean/actions/workflows/ci.yml)

</div>

---

OxiClean figures out what distro you're on and does the right thing. That's basically it.

```
$ oxiclean -A -y

    ⚡ Oxi Clean  v1.8.0
    Fast Cross-Distribution Linux System Cleaner
    ──────────────────────────────────────────────

  System: CachyOS
  Distro: Arch Linux (pacman)
  AUR: paru, yay
  Flatpak: detected ✔
  ⚠ HDD detected — cleanup may take longer

  🔐 Requesting privileges (sudo)...

  ━━▶ User Cache
    ⊘ Some dev-tool caches skipped — remove them with --dev
    ✔ Freed 113.30 MB

  ━━▶ Package Cache
    ✔ pacman cache cleaned

  ━━▶ Orphaned Packages
    ✔ No orphans found

  ━━▶ AUR Cache
    ✔ paru — already clean
    ✔ yay — already clean

  ━━▶ Flatpak
    ✔ No unused runtimes

  ━━▶ Journal
    ✔ Already under 50M (41.90 MB) — nothing to vacuum

  ━━▶ Trash
    ✔ Trash is empty

  ━━▶ Crash Dumps
    ✔ systemd-coredump: already empty

  ══════════════════════════════════════════════
  ⚡ Total freed: 113.30 MB
  ⏱  Completed in: 6.48s
  ══════════════════════════════════════════════
```

*(Real run on CachyOS with a 5400rpm HDD, on a system cleaned recently — hence the `already clean` lines. The `⊘` line is the safety guard in action: dev-tool caches under `~/.cache` are left for `--dev` to handle with official tool commands or validated direct deletion, and model weights (HuggingFace/torch) are kept silently — nothing here ever deletes them. Every installed AUR helper is cleaned and reports its own figure. The helpers print plenty of their own output during a run; it's captured so the report stays readable — pass `--verbose` if you want to see it, and a command that fails shows its stderr either way.)*

---

## What it cleans

**System stuff** (the default with `--all`):
- `~/.cache` — the obvious stuff, but it **spares expensive caches**: HuggingFace/torch
  model weights (multi-GB, and nobody clears a 40 GB model as routine cleanup) are kept
  silently, and dev-tool caches that `--dev` owns are left for `--dev` to handle (with a
  one-line hint in human output; quiet and JSON modes suppress it). The default
  Chrome/Chromium (`~/.cache/google-chrome`, `google-chrome-beta`, `chromium`) and
  Firefox (`~/.cache/mozilla`) caches are cleaned only when their browser is confirmed
  not running; a running browser or unknown process status leaves that cache intact
  and reports the skip in human output.
- Package manager cache (pacman, apt, dnf, zypper, xbps, apk, portage...)
- Orphaned packages — things nothing depends on anymore
- AUR helper cache (paru, yay, trizen, etc.) — *every* helper you have installed,
  not just the first one found. Two helpers installed and one in use is common,
  and the unused one keeps accumulating clone/build caches.
- Flatpak unused runtimes
- Snap disabled revisions
- Systemd journal logs
- Trash
- `/tmp` — regular files with an access time at least 24 hours old, and stale empty directories
- Crash dumps — systemd-coredump and Apport reports (they can hold passwords/keys
  from the crashed process, so clearing them is a small privacy win too)
- Nix garbage collection — works on any distro that has `/nix/store`, not just NixOS

The `/tmp` cleaner removes regular files whose recorded access time is at least
24 hours old. Afterward, it removes only empty directories, deepest first, when
their access and modification times captured before scanning are both at least
24 hours old. Directories with remaining or inaccessible/skipped contents stay,
and `/tmp` itself is never removed. Dry runs report counts for selected files
and eligible directories; directory details include those that would become
empty after selected files are removed. Symlinks, sockets, and other special
files are kept, and directories on another device are not traversed. It runs as
the invoking account, without a helper or automatic privilege escalation;
unreadable paths and deletion failures are reported. Reading directories during
a scan, including `--dry-run`, can update their access times, so a later run may
keep directories selected by an earlier preview. Access times depend on
filesystem mount options such as `relatime` or `noatime` and may not reliably
reflect actual recent use, so this is not a guarantee that a file is inactive.

**Dev tool caches** (opt-in with `--dev`, not part of `--all`):
- Node ecosystem: npm, Yarn (Classic + Berry global caches require `--deep`),
  pnpm, bun, Corepack, deno
- Python: uv, pipenv, poetry (cache only — your virtualenvs stay), conda (`conda clean`, never your envs)
- pip cache (needs `--deep`; purged through `pip`, or `pip3` when `pip` is unavailable)
- Rust: Cargo registry archives/sources and git databases/checkouts (all require
  `--dev --deep`; honors `CARGO_HOME`); when multiple rustup toolchains are
  installed, `--dev` prints a review-only hint without removing or counting them
- Go modules (needs `--deep` since it re-downloads)
- Ruby gems (old versions), PHP composer, Maven, and Gradle's local build cache;
  Gradle's downloaded dependencies require `--deep`
- C/C++: ccache, and .NET: NuGet global packages
- GitHub CLI: its local response cache through `gh config clear-cache` while `gh`
  is idle (never remote GitHub Actions caches)
- mise: cache contents are cleared only while mise is idle; installed tools,
  plugins, configuration, and state are preserved
- Codex: direct regular files in `$CODEX_HOME/log` (or `~/.codex/log`) older
  than 30 days, while Codex is idle; SQLite diagnostics and all other Codex
  state are preserved; abandoned marketplace upgrade staging older than 24 hours
  is removed while Codex is idle; superseded app-server daemon releases are
  pruned while holding Codex's installer lock, with current, recorded, and running
  releases kept
- OpenCode: provider-package cache contents under `$XDG_CACHE_HOME/opencode`
  (or `~/.cache/opencode`) require `--deep` and an idle OpenCode process; the
  cache root, credentials, configuration, and data are preserved

**Docker unused data** (opt-in with `--docker`, not part of `--all`):
- Images not used by any container and Docker build cache, removed through
  Docker's own `image prune` and `builder prune` commands
- Containers (including stopped containers), networks, and volumes are never
  removed
- Remote targets are skipped unless explicitly selected with `DOCKER_CONTEXT`
  or `DOCKER_HOST`. Remote reclaimed bytes are reported but never counted as
  local disk savings

**Project artifacts** (opt-in with `--projects-root`, not part of `--all`):
- Node artifacts `node_modules`, `dist`, `.next`, `.nuxt`, `.output`, `.turbo`,
  `.parcel-cache`, `.angular`, `.svelte-kit`, `.astro`, `coverage`, and `.expo`
  belonging to the nearest `package.json`
- Python artifacts `venv`, `.venv`, `.pytest_cache`, `.mypy_cache`, `.tox`,
  `.nox`, `__pycache__`, and `dist` belonging to the nearest `pyproject.toml`,
  `setup.py`, or `setup.cfg`
- Cargo `target` directories belonging to the nearest `Cargo.toml`
- .NET `bin` and `obj` directories belonging to the nearest `*.csproj`,
  `*.fsproj`, or `*.vbproj` marker (`*.sln` files never establish ownership)
- Composer `vendor` directories belonging to the nearest `composer.json`
- Gradle `.gradle` directories belonging to the nearest `settings.gradle`,
  `settings.gradle.kts`, `build.gradle`, or `build.gradle.kts`
- Terragrunt `.terragrunt-cache` directories belonging to the nearest
  `terragrunt.hcl`
- Dart `.dart_tool` directories belonging to the nearest `pubspec.yaml`
- Zig `.zig-cache` and `zig-out` directories belonging to the nearest `build.zig`
- Swift `.build` directories belonging to the nearest `Package.swift`
- CMake `build` and `.cxx` directories belonging to the nearest exact
  `CMakeLists.txt`; `build` additionally requires an immediate `CMakeCache.txt`
  or `build.ninja`
- Meson `build` directories belonging to the nearest exact `meson.build`;
  `build` additionally requires an immediate `CMakeCache.txt` or `build.ninja`
- Shared `dist` directories use the nearest Node or Python marker; a `dist`
  without one is preserved
- `build` and `.cxx` are exact names. An ordinary `build` without its nearest
  CMake or Meson marker, or without the immediate generated-build guard, is
  preserved. `.cxx` is CMake-only; Meson and unrelated markers never authorize
  it. Missing guard evidence is reported as `artifact_guard_failed`; filesystem
  uncertainty is preserved and reported as an incomplete scan.
- .NET `obj` is eligible only with recursive `project.assets.json` or an exact
  `<project-filename>.nuget.g.props`/`.targets` file matching the marker
  extension. .NET `bin` is eligible only with a recursive output named exactly
  `<project-stem>.dll`, `.exe`, `.pdb`, `.deps.json`, or `.runtimeconfig.json`.
  Missing, mismatched, or ambiguous generated shape is preserved.
- Same-named `vendor`, `.gradle`, `.terragrunt-cache`, `.dart_tool`, `.zig-cache`,
  `zig-out`, and `.build` directories without their exact supporting marker are
  preserved; `.build` is Swift-only. Markerless `bin` and `obj` directories are
  also preserved.
- Discovery leaves `.cache`, `.vscode-test`, and `Pods` subtrees untouched, along
  with the exact local cache layouts `tmp/bun-cache` and `.tmp-go/gomodcache`.
  These exclusions apply below the explicitly selected root, not to the root
  itself. Other hidden directories, `.worktrees`, `.references`, `tmp`, and
  `storage` remain traversable. Artifact-shaped directories without supporting
  markers are preserved and pruned without becoming report candidates; ordinary
  files with artifact names are ignored.
- Only artifacts older than `--projects-min-age` are eligible; the default is 7
  complete days

It handles **50+ distributions** across 10 package manager families. If you're on something obscure it doesn't know, it'll still clean the universal stuff (cache, trash, journal, Flatpak, Snap) without complaining.

## Installation

**Quick install (prebuilt binary):**
```bash
curl -fsSL https://raw.githubusercontent.com/croaky-fx/oxiclean/main/install.sh | sh
```
Detects your CPU and libc (glibc/musl), downloads the latest release to a temp
dir, verifies it, and installs to `/usr/local/bin` (asks for sudo only for that
final step). Force a libc with `OXICLEAN_LIBC=musl` if auto-detection is wrong.

**Arch (AUR):**
```bash
paru -S oxiclean
# or yay -S oxiclean
```

**From source:**
```bash
git clone https://github.com/croaky-fx/oxiclean.git
cd oxiclean
cargo build --release
sudo install -Dm755 target/release/oxiclean /usr/local/bin/oxiclean
```
or
```bash
cargo install --git https://github.com/croaky-fx/oxiclean.git
```

**Manual (prebuilt binary):**
```bash
curl -LO https://github.com/croaky-fx/oxiclean/releases/latest/download/oxiclean-x86_64-linux-gnu
chmod +x oxiclean-x86_64-linux-gnu
sudo install -Dm755 oxiclean-x86_64-linux-gnu /usr/local/bin/oxiclean
```

Requires: Linux. Sudo or doas is needed only for some system operations;
project cleanup never escalates. Building from source needs Rust 1.89+.

---

## Updating

If you installed the prebuilt binary (via `install.sh` or by hand), update in
place:

```bash
oxiclean --update
```

It checks GitHub for a newer release, shows the release notes, and — after you
confirm — downloads the right binary for your CPU and libc, verifies it, and
swaps it in atomically. Use `oxiclean --update -y` to skip the prompt (handy in
a cron job). Networking is built in (via `ureq` + `rustls`), so no `curl` or
`wget` is required.

If oxiclean was installed by a **package manager** (AUR, apt, …), `--update`
won't touch it — self-updating a managed binary would corrupt the package
database. It tells you the right command instead (e.g. `paru -Syu oxiclean`).

Unsupported CPU architectures (anything other than x86_64 / aarch64) are asked
to build from source rather than downloading a binary that doesn't exist.

---

## Usage

I'd recommend running with `--dry-run` first, at least the first time:

```bash
# See what would happen, touch nothing
oxiclean --all --dry-run

# Run it
oxiclean --all

# Run it without asking questions
oxiclean --all --yes

# Quieter output (nice for cron / CI)
oxiclean --all --yes --quiet

# Go deeper (more aggressive — pacman -Scc, flatpak repair, etc.)
oxiclean --all --yes --deep
```

You can also target specific things if you don't want to clean everything:

```bash
oxiclean --cache --trash
oxiclean --packages --orphans
oxiclean --journal
oxiclean --flatpak --snap
oxiclean --coredumps           # just clear saved crash dumps
oxiclean --tmp --dry-run       # preview stale files and eligible empty directories
oxiclean --docker --dry-run    # preview unused Docker images and build cache
```

For project artifacts, pass a single projects root. The root must be an existing
readable directory and is the entire traversal boundary:

```bash
oxiclean --projects-root ~/src --dry-run
oxiclean --projects-root ~/src --projects-min-age 14 --dry-run
oxiclean --projects-root ~/src --projects-min-age 14

# Node, Python, Cargo, .NET, Composer, Gradle, Terragrunt, Dart, Zig, Swift,
# CMake, and Meson artifacts are handled together in one tree
oxiclean --projects-root ~/src/workspaces --dry-run --json | jq .projects

# A mixed monorepo is fine: nested markers own only the families they support
# ~/src/workspaces/web/{package.json,node_modules}
# ~/src/workspaces/web/python/{pyproject.toml,.venv}
# ~/src/workspaces/native/{CMakeLists.txt,build/CMakeCache.txt}

# For example, these paths are guarded candidates:
# ~/src/workspaces/cmake-app/{CMakeLists.txt,build/CMakeCache.txt,.cxx/}
# ~/src/workspaces/meson-app/{meson.build,build/build.ninja}
oxiclean --projects-root ~/src/workspaces --dry-run --json \
  | jq '.projects.candidates[] | select(.path == "cmake-app/build" or .path == "cmake-app/.cxx" or .path == "meson-app/build")'

# .NET bin/obj and CMake/Meson build directories need their exact generated shape
oxiclean --projects-root ~/src/dotnet-workspace --dry-run
```

Project cleanup never requests sudo or doas. It skips tracked, recent, mounted,
unreadable, changed, and not-owned artifacts rather than deleting when
safety cannot be established. Only the exact markers and artifact names listed
above establish ownership; same-named directories without a supporting marker
are preserved. CMake uses the exact `CMakeLists.txt` marker and may clean
`.cxx`; Meson uses the exact `meson.build` marker but never authorizes `.cxx`.
Both may clean an exact `build` only when its immediate children include a
regular `CMakeCache.txt` or `build.ninja`; nested evidence does not qualify.
.NET `bin` and `obj` additionally need the exact generated-shape evidence
described above; solution files alone do not qualify. Use `--dry-run` before a
real project cleanup. `DerivedData`, `Pods`, whole project directories, and
whole worktree directories are outside the candidate allowlist and are never
deletion targets. Traversal stays below the canonical root, follows no
symlinks, prunes VCS administrative directories, and has no arbitrary depth or
entry cap. These checks fail closed when the filesystem changes, but they are
not a hostile-race-proof guarantee.

Or run everything *except* a couple of things with `--skip` (only valid
alongside `--all`):

```bash
oxiclean --all --skip packages         # everything but the package cache
oxiclean --all --skip journal,orphans  # keep logs and orphaned packages
```

Valid names are `cache`, `packages`, `orphans`, `aur`, `flatpak`, `snap`,
`journal`, `trash`, `coredumps`, and `tmp`.

For scripts and cron, `--json` prints a single machine-readable line instead of
the human report — no banner, no colors, no prompts. `--verbose` cannot add
helper output to JSON; `--update --json` is invalid because self-update has no
JSON report schema:

```bash
oxiclean --all --yes --json | jq .total_freed_bytes

# Inspect project candidates and their status
oxiclean --projects-root ~/src --dry-run --json | jq .projects
```

Project JSON reports include root-relative candidates, their status, age,
threshold, and observed bytes. A selected project run also reports its byte
total as `operations.projects`; runs without `--projects-root` emit
`"projects": null`.

Exit status is 0 for successful cleanup, dry-runs, and clean no-ops; 1 for an
incomplete project scan or failed deletion; and 2 for invalid arguments or an
invalid projects root. A project failure still produces the complete project
object in `--json` before exit 1. Native Clap parse, dependency, value, and
conflict errors happen before the JSON contract begins, use Clap's normal
stderr output, and exit 2. A parsed invalid projects root exits 2 with the full
JSON report; its `projects.root` contains the requested input (lossily rendered
if needed) rather than a canonical path, and its warning reports
`incomplete_scan` because validation did not produce a canonical root.

### Cleaning dev tool caches

If you're a developer your `~/.cargo`, `~/.npm`, `~/.cache/pip` and friends can
add up to several GB. The `--dev` flag scans them all and shows you what's
there before touching anything:

```bash
oxiclean --dev --dry-run    # scan and show the table, no changes
oxiclean --dev              # clean the safe stuff
oxiclean --dev --deep       # also clean caches that'll re-download
```

It looks like this:

```
  ━━▶ Dev Cache
    ℹ Scanning...
      • npm                    542.56 MB   ⚠ re-download on next install
      • npm cache verify          --      ✓ gc unreferenced
      • pnpm                     5.74 KB   ✓ store prune
      • pip                      9.83 MB   ⚠ re-download on next install
      • uv                     305.98 MB   ✓ safe
      • nuget                   33.40 MB   ✓ safe
      • cargo registry/src     147.99 MB   ⚠ re-extract; offline/IDE impact
      • cargo git/checkouts     82.41 MB   ⚠ re-extract; offline/IDE impact
      • cargo registry/cache    43.84 MB   ⚠ re-download on next build
      • cargo git/db            21.17 MB   ⚠ re-download on next build
      • go modules             230.37 MB   ⚠ re-download on next build
      ─ Total: 1.28 GB   |   Will clean now: 1.01 GB
      ℹ Pass --deep to also clean caches that trigger re-downloads
    ✔ Freed 1.01 GB
```

A few things it explicitly *won't* do — the ones that bite people:
- Cargo cleanup honors `CARGO_HOME` (falling back to `~/.cargo`) and preserves
  `bin/`, config, credentials, `registry/index`, and toolchains
- pnpm's store is hardlinked into every `node_modules` on the disk, so wiping it
  breaks every project — it runs bounded `pnpm store prune` commands for the
  installed PATH/mise versions instead, only while pnpm is idle. Relocated stores
  under the user cache remain protected from `--cache`
- npm's configured cache and log paths are honored independently. Ordinary
  `--dev` runs `npm cache verify` to collect unreferenced content and clears
  diagnostic logs; full `_cacache` and `_npx` clearing requires `--dev --deep`.
  Active npm/npx work, including tools executing from `_npx`, blocks deletion
- Yarn's global Classic and Berry caches are only cleared with `--dev --deep`.
  Classic honors `YARN_CACHE_FOLDER` or a validated Yarn 1 `yarn cache dir`;
  Berry honors `YARN_GLOBAL_FOLDER`. Project `.yarn/cache` directories are never
  targeted, and relocated global caches under the user cache remain protected
  from `--cache`
- Bun's global package cache is only cleared with `--dev --deep`; when Bun is
  installed, its own cache command resolves and clears the active cache root
- Corepack's package-manager cache is only cleared with `--dev --deep`, using
  `corepack cache clean` with download prompts disabled. If Corepack is absent
  or its command fails, the cache is preserved; installed shims are never targeted
- poetry's `virtualenvs/`, Gradle's `wrapper/`, `jdks/`, init scripts and
  properties, npm globals, and aura's restore points are all preserved
- Codex log cleanup is shallow and age-gated: it never enters subdirectories or
  touches SQLite diagnostics, sessions, authentication, or configuration.
  Marketplace cleanup is also shallow and age-gated, removing only 24-hour-old
  `marketplace-upgrade-*` staging while Codex is idle; it is lock-free and never
  touches `marketplace-add-*`, backups, completed marketplaces, or other `.tmp`
  contents.
  Daemon release cleanup follows Codex's lock and retention pointers and leaves
  staging, symlinked, malformed, or active releases alone

Each of those is enforced by a test. [Full list and rationale →](DETAILS.md#what-it-spares-and-why)

`--all` does *not* include `--dev`, `--docker`, project cleanup, or filesystem
TRIM. These operations have different scope or tradeoffs and must be selected
explicitly.

### All flags

```
Options:
  -c, --cache                        Clean user cache (~/.cache)
  -p, --packages                     Clean package manager cache
  -o, --orphans                      Remove orphaned packages
  -a, --aur                          Clean AUR helper cache (Arch-based only)
  -f, --flatpak                      Clean Flatpak unused runtimes & cache
  -s, --snap                         Clean Snap disabled revisions & cache
  -j, --journal                      Vacuum systemd journal logs
  -t, --trash                        Empty trash
  -C, --coredumps                    Clear crash dumps (systemd-coredump & Apport)
      --tmp                          Clean stale files and empty directories in /tmp (24 hours)
  -D, --dev                          Clean dev-tool caches (npm, cargo, pip, ...)
      --docker                       Remove Docker images unused by any container and Docker build cache (opt-in; never removes containers, networks, or volumes)
  -T, --trim                         TRIM SSD/NVMe filesystems (not in --all)
   -A, --all                          Run all system cleanup operations (not projects/dev/Docker/trim)
       --skip <OPS>                   Skip operations when using --all (comma-separated)
       --projects-root <DIR>          Scan and clean stale project artifacts below DIR (opt-in; not included in --all)
       --projects-min-age <DAYS>      Minimum age in whole days for project artifacts (requires --projects-root) [default: 7]
  -d, --deep                         Enable aggressive/deep cleaning mode
  -y, --yes                          Skip all confirmation prompts
  -n, --dry-run                      Preview actions without making changes
  -q, --quiet                        Reduce output noise (good for cron / CI)
      --json                         Machine-readable JSON output (implies non-interactive)
  -v, --verbose                      Show raw helper command output (captured by default)
  -u, --update                       Update to the latest GitHub release
      --generate-completion <SHELL>  Print shell completion script and exit
  -h, --help                         Print help (see more with '--help')
  -V, --version                      Print version
```

### Shell completions

```bash
oxiclean --generate-completion bash > ~/.local/share/bash-completion/completions/oxiclean
oxiclean --generate-completion zsh  > ~/.local/share/zsh/site-functions/_oxiclean
oxiclean --generate-completion fish > ~/.config/fish/completions/oxiclean.fish
```

Also supports `elvish` and `powershell`.

---

## Supported distros

| Family | Package Manager | Cache | Orphans |
|--------|----------------|:-----:|:-------:|
| Arch, Manjaro, EndeavourOS, Garuda, CachyOS, Artix... | `pacman` | ✅ | ✅ |
| Debian, Ubuntu, Mint, Pop!_OS, Kali, MX... | `apt` | ✅ | ✅ |
| Fedora, RHEL, CentOS, Rocky, Alma, Nobara... | `dnf` / `yum` | ✅ | ✅ |
| openSUSE Leap, Tumbleweed, MicroOS... | `zypper` | ✅ | ✅ |
| NixOS | `nix` | ✅ | ✅ |
| Void Linux | `xbps` | ✅ | ✅ |
| Alpine, postmarketOS | `apk` | ✅ | ⚠️ |
| Gentoo, Funtoo, Calculate | `portage` | ✅ | ✅ |
| Solus | `eopkg` | ✅ | ✅ |
| Clear Linux | `swupd` | ✅ | ℹ️ |
| Fedora Atomic (Silverblue, Kinoite, Bazzite) | `rpm-ostree` | ✅ | ℹ️ |
| Immutable / read-only (SteamOS, MicroOS…) | atomic image | ➖ | ➖ |

Atomic systems are handled specially: Fedora Atomic uses `rpm-ostree cleanup -bm`
(safe base + metadata only). Other immutable systems with a read-only `/usr`
skip package-cache cleanup entirely — their OS space is reclaimed by atomic
image swaps, not the package manager — while user-level cleanup still runs.

---

## Good to know

**Routine system cleanup targets caches, package leftovers, logs, and trash.**
It doesn't scan live documents or downloads; trash may contain files you put
there. Opt-in `--projects-root` can remove the listed stale build artifacts
inside your chosen tree; use `--dry-run` to inspect candidates first.
Home trash uses an absolute, non-empty `$XDG_DATA_HOME`, falling back to
`~/.local/share` when it is unset, empty, or relative; legacy `~/.Trash` is also
cleaned.
Unsafe or unreadable trash roots are skipped without blocking other roots.

**Results vary a lot.** Whether you free 5 MB or 2 GB depends on how long since you last cleaned, your distro, and your disk. The value isn't the number — it's not having to remember ten commands for ten distros.

**`--deep` is more aggressive.** `pacman -Scc`, `flatpak repair`, cached packages that'll re-download. Run `--dry-run --deep` first if unsure.

**It needs sudo or doas for some things** — package cache, orphan removal, journal. Detected at startup; on Alpine and Void where `doas` is the default, no configuration needed. User-level operations (`--cache`, `--trash`, `--dev`, `--docker`) never ask.

**Privileged commands are resolved to absolute system paths**, never through `$PATH` — a binary you didn't install can't be run as root through this tool. See [DETAILS.md](DETAILS.md#security).

Dev-tool owner commands run without privilege, have bounded runtimes, and use
the invoking user's tool path. Busy guarded caches are left intact. Generic
`--cache` cleanup also preserves known dev caches, relocated tool roots, model
weights, and cache-adjacent state instead of wiping those trees wholesale.

**Project cleanup is deliberately separate.** `--projects-root` is opt-in and
is not enabled by `--all`. It never escalates privileges. The canonical root is
the containment boundary, and the filesystem root, your home directory, and
protected system subtrees are rejected as roots. Nested projects own artifacts
through their nearest exact supporting marker; a same-directory Node and Python
marker pair uses `package.json` as the deterministic `dist` identity marker.
Composer, Gradle, Terragrunt, Dart, Zig, and Swift use only their exact markers
for their listed artifact families. In particular, `.build` is claimed only by
`Package.swift`; unowned names are preserved. Uncertain descendants are
preserved and reported instead of being forcefully removed.

Project output lists actions and deletion failures by default, with counts for
recent artifacts and safe exclusions. Repeated scan warnings are grouped by
containing directory and reason, showing up to three example paths, and candidate
failures are not printed twice. `--verbose` shows individual retained, skipped,
and preserved candidates and every unique traversal warning. `--quiet` keeps
actions, no-op results, and warning summaries but hides counts and hints.
`--json` still emits exactly one object with all evaluated candidate and warning
records; discovery-pruned paths are not candidates. Symlink artifacts with
supporting markers use the deterministic `skipped` reason `symlink` and are never
followed or deleted. Incomplete scans still exit 1 in every output mode.
See [the project discovery and reporting policy](docs/projects-cleanup.md) for
the exact boundaries and regression requirements.

**HDD warning.** If your root filesystem lives on a spinning disk, you'll see a heads-up at startup that cleanup may take a while. Reading directory sizes on an HDD with millions of small files (looking at you, `~/.cargo/registry`) is genuinely slow. Not a bug, just physics.

**Cron-friendly:**
```
0 3 * * 0 /usr/local/bin/oxiclean --all --yes --quiet
```
Avoid `--deep` in automated runs. Add `--dev` if you want dev caches included.

---

## More documentation

**[DETAILS.md](DETAILS.md)** covers the longer story:

```
/etc/os-release
  ID=arch          → pacman
  ID=ubuntu        → apt
  ID=fedora        → dnf
  ID=opensuse-...  → zypper
  ID_LIKE=arch     → pacman  (for derivatives)
  (unknown)        → universal cleaning only
```

Freed space is measured rather than estimated: command-driven cache cleanup
compares directory sizes before and after, while direct dev-cache and trash
deletion credits validated scan-time entries actually removed. Orphan removal
cannot be measured as one cache tree, `fstrim` works on device blocks, and Nix
reports its own freed total.

The binary is a single file. It uses `clap` for CLI
parsing, `colored` for terminal colors, `clap_complete` for shell completions,
and `ureq` + `rustls` for the built-in `--update` command — the TLS stack is
what takes most of the size, but it means self-update needs no external `curl`
or `wget`. The `musl` build has no runtime dependencies at all (fully static).

---

## Project structure

```
oxiclean/
├── Cargo.toml
├── PKGBUILD
├── install.sh      # Prebuilt-binary installer (curl | sh)
├── tests/
│   ├── cli_test.rs
│   └── distro-smoke/ # Digest-pinned Docker guard probes and Void/Alpine/openSUSE cache scenarios
└── src/
    ├── main.rs     # CLI parsing, orchestration, summary
    ├── detect.rs   # Distro detection, privilege/disk detection
    ├── clean.rs    # System cleaning operations
    ├── dev.rs      # Dev-tool cache cleanup (npm, cargo, pip, ...)
    ├── docker.rs   # Opt-in Docker image/build-cache cleanup
    ├── projects.rs # Opt-in project artifact cleanup (--projects-root)
    ├── update.rs   # Self-update: asset selection, verification, safe replacement
    └── utils.rs    # Trusted execution, output modes, root validation, measured deletion
```

---

## Testing

```bash
cargo test
cargo test -- --nocapture  # with output
cargo clippy -- -D warnings
cargo fmt -- --check
```

Unit tests live in `src/*.rs`; compiled-binary CLI regression tests live in
`tests/*.rs`. They cover validated roots and scan-manifest binding for
dev caches and trash, including XDG fallback, legacy trash, independent orphan
entries, and unsafe symlink roots; changed-entry accounting, project marker/shape and
eligibility checks, Codex daemon lock/retention/activity guards, and JSON stdout
ownership including fake-Docker target pinning, remote safeguards, prune scope,
accounting, and the `--update --json`
conflict. Self-update tests cover private staging and identity-safe cleanup,
target-parent owner/mode policy, atomic replacement, ownership, verification
and privileged replacement without escalation. See [DETAILS.md](DETAILS.md#testing)
for the safety seams and non-Cargo checks.

The MSRV is Rust 1.89. POSIX shell tests check installer mapping/failures and
release workflow contracts. Release-asset validation checks ELF machine, libc
and version for the four GNU/musl x86_64/aarch64 names before publication. Its
self-test needs working x86_64 GNU and musl artifacts/toolchains, `readelf`,
and `gcc -static` with glibc static libraries for a deliberately mislabeled
static-GNU fixture; it is not a dependency-free Cargo test.

The opt-in distro smoke tests require Docker and x86_64 GNU/musl release
binaries. After building both targets, run
`sh tests/distro-smoke/run.sh target/x86_64-unknown-linux-gnu/release/oxiclean target/x86_64-unknown-linux-musl/release/oxiclean`
to exercise all three distros in fresh containers. Add `--probe` before the
binary paths to run only the three guarded image/binary probes.
For Void cache regression coverage, replace `--probe` with `void`: two fresh
containers install curl through xbps, then verify normal cleanup retains its
archive and deep cleanup removes it after uninstall. Use `alpine` to verify
that a fetched archive matching installed BusyBox survives normal cleanup and
that deep cleanup removes every regular APK cache file in a separate container.
Use `opensuse` to verify a real repository refresh seeds `raw` or `solv`
metadata and that normal zypper cleanup shrinks the complete zypp cache and
reports freed bytes.
Only the binary is mounted read-only into each container. Run
`sh tests/distro-smoke/static_check.sh` to check the harness's host-safety
constraints.
The manual/weekly `distro-smoke` workflow builds both x86_64 targets and runs
these five fresh-container cases; failed runs upload only the scenario log.
These guarded container cases do not cover immutable/atomic-system VM paths.

The interesting tests aren't the trivial "does this format correctly" checks —
they're the regression guards: user-installed owner commands retaining their
path, timing out without pipe deadlocks or zombies, and guarded caches staying
intact while matching processes run; default Chrome/Chromium/Firefox caches
being cleaned only when idle, surviving busy or unknown status and browser
startup between scanning and removal, with skip chatter excluded from JSON;
Bun cache cleanup requiring `--deep`, using
its authoritative custom root and owner command without falling back after a
failure, and preserving its installed binaries and orphaned default cache;
Corepack cache precedence, deep gate, scoped owner command, failure preservation,
and generic-cache protection; Yarn generation-aware discovery, overrides, deep
and dry-run gates, project-cache preservation, fail-closed probes, measured
deletion, and generic-cache protection; pnpm multi-version store discovery, bounded probes
and owner commands, active-process guards, canonical store deduplication, and
relocated-store protection from generic cleanup; npm configured cache/log discovery, fail-closed
probes, shallow verify, deep isolation, dry-run behavior, and active npm/npx
guards; OpenCode default/custom XDG cache isolation, deep and dry-run gates,
busy/unknown process guards, and state preservation; the
dev cleaner never targeting `~/.cargo/bin`,
`~/.cache/pypoetry/virtualenvs`, or `~/.gradle/wrapper`; `--cache` never
selecting protected dev, model, relocated, or cache-adjacent state trees for
deletion, and never claiming silently protected state can be cleaned with
`--dev`; `--all` never enabling
`--dev`/`--docker`/`--trim` or project cleanup; `/tmp` access-age, directory-age,
empty-only cleanup, dry-run, symlink-preservation, and low-FD traversal tests;
project roots and CMake/Meson/Cargo/Node/Python/
.NET/Composer/Gradle/Terragrunt/Dart/Zig/Swift ownership, exact artifact allowlists,
shared `dist` mapping, guarded
.NET `bin`/`obj` and CMake/Meson `build`, CMake-only `.cxx`,
solution-file exclusion, Swift-only `.build`, relative
reports, dry-runs, recent artifacts, quiet output, JSON status, and no-privilege
project runs staying within their contracts; trizen's clean staying scoped to
the AUR cache
so a plain run can't wipe every cached pacman package; aura's prune lists never
naming `snapshots/` (saved restore points) or `hashes/` (build bookkeeping), and
its cache dir never being wiped wholesale in either mode; deferring an AUR
helper's cache to the AUR section never stranding it when that section isn't
running; each measured cache path matching what its clean command actually
clears (a mismatch silently under-reports); hostile `PORTAGE_TMPDIR` values
never resolving to a deletable path, and the Gentoo build-tmp cleanup clearing
contents while leaving the directory itself; `--json` output parsing as valid
JSON; read-only-rootfs detection matching only the exact `ro` mount flag; and
self-update refusing to overwrite a package-manager-owned binary. Those are the
ones that would actually ruin someone's day.

The Void, Alpine and openSUSE cache regressions have fresh-container checks
rather than relying only on package-manager documentation. Immutable-system
paths still need separate real-system or VM testing.

---

## Contributing

```bash
git clone https://github.com/croaky-fx/oxiclean.git
cd oxiclean
cargo build && cargo test
```

**Adding a new distro** — the process is pretty mechanical:
1. Add a variant to the `Distro` enum in `detect.rs`
2. Add its ID to the detection arrays
3. Add cache cleaning in `clean.rs → pkg_cache()`
4. Add orphan removal in `clean.rs → orphans()` (skip if the distro is atomic/immutable — it has no orphans)
5. Update the README table
6. Test it in a suitable container or VM, and compare cache bytes before and
   after; immutable-system detection needs real-system/VM testing

**Things I'd love help with:**
- Testing on immutable systems (Silverblue, Kinoite, Bazzite, SteamOS, MicroOS) — the atomic/read-only paths are the newest and least battle-tested
- **Testing on a real `aura` install.** aura has no command that cleans its own
  cache (`-Sc` passes through to pacman; `-Cc` is the downgrade namespace, takes a
  mandatory version count, and also targets the pacman cache), so oxiclean clears
  `~/.cache/aura/builds` directly, with built tarballs and AUR git clones behind
  `--deep`, and `snapshots/` (restore points) plus `hashes/` (build bookkeeping)
  never touched. That logic is covered by unit tests but has only been exercised
  against a stubbed binary and a hand-made directory tree — a check against a
  real aura install, especially that the directory names still match, would be
  genuinely useful.
- More dev tools in `--dev` (mix, rebar, sbt...)
- Better distro-specific docs for Alpine / Void / Nix edge cases
- A couple more real-world smoke tests on HDD systems

---

## FAQ

<details>
<summary>Is <code>--all --yes --deep</code> safe to run?</summary>

It removes cached packages (not installed ones), orphaned packages, old Nix generations, and vacuums journal logs. Your software and personal files are never touched. If unsure, run `--dry-run` first.
</details>

<details>
<summary>Does it work on my distro?</summary>

If it's based on any supported family (Arch, Debian, Fedora, openSUSE, Void, Alpine, Gentoo, Solus, Clear, NixOS) — yes. Unknown distros still get universal cleaning: cache, trash, journal, Flatpak, Snap.
</details>

<details>
<summary>Will <code>--dev</code> break my Rust/Node/Python projects?</summary>

No. Without `--deep` it only removes things rebuilt locally with no network and
runs npm's supported cache verification/garbage collection. With `--deep` it
also clears caches that *will* re-download, including npm/npx, Bun, Corepack,
and all four Cargo caches. Cargo sources and checkouts must then re-extract,
which can affect offline builds and IDE analysis. Pip's cache is purged through
`pip` (or `pip3` when `pip` is unavailable), so don't run deep cleanup on a
metered connection.

Cargo cleanup honors `CARGO_HOME` and preserves `bin/`, config, credentials,
`registry/index`, and toolchains. It is skipped while Rust builds or analysis
are active, and unknown process state fails closed. npm globals, Python
environments and installed packages, poetry virtualenvs, and gradle's wrapper
are also preserved by design, with tests that fail loudly if anyone changes
that.
</details>

<details>
<summary>How is this different from BleachBit?</summary>

BleachBit is GUI-based, Python-dependent, and focuses on cleaning inside specific applications. OxiClean is a single CLI binary for system-level cleanup that works the same way whatever distro you're on. Different tools for different jobs.
</details>

<details>
<summary>Why Rust?</summary>

Honestly, I wanted to learn it. Also: single static binary, no interpreter to install, fast, and the type system catches a lot of bugs before they ship.
</details>

<details>
<summary>Did you use AI?</summary>

Yes — this project is AI-assisted, alongside my own work, across docs, code, and test-writing.
</details>

---

## License

MIT — see [LICENSE](LICENSE).

---

<div align="center">

*OxiClean = Oxide (Rust) + Clean — no connection to any commercial cleaning product.*

[⬆ Back to top](#-oxiclean)

</div>
