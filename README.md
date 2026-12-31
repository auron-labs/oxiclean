# OxiClean

OxiClean is a Linux command-line cleaner for system caches, development caches,
and stale project build artifacts, with explicit operation selection and
filesystem checks before deletion.

## Install

Prebuilt binaries cover x86_64 and aarch64 Linux, each for GNU libc or musl.

With [`bin`](https://github.com/aaronflorey/bin):

```sh
bin install github.com/auron-labs/oxiclean
oxiclean --version
```

Update a `bin` install with `bin update oxiclean`.

Or use the install script, which picks the binary for your architecture and libc
and installs it to `/usr/local/bin`, requesting privileges when necessary. It
needs `curl` or `wget`:

```sh
curl -fsSLO https://raw.githubusercontent.com/auron-labs/oxiclean/main/install.sh
less install.sh
sh install.sh
```

Set `OXICLEAN_LIBC=gnu` or `OXICLEAN_LIBC=musl` only when detection needs
overriding. To update a script install, review the release notes and run
`oxiclean --update`. It downloads over HTTPS only and gives up on a transfer
that stalls. Package-manager-owned installs must be updated through their
package manager.

You can also download `oxiclean-<arch>-linux-<libc>` and `checksums.txt` from the
[releases page](https://github.com/auron-labs/oxiclean/releases).

To build from source instead, with Rust 1.91 or newer and a C compiler/linker:

```sh
git clone https://github.com/auron-labs/oxiclean.git
cd oxiclean
cargo install --path . --locked
```

Rebuild a source install with `cargo install --path . --locked --force`.

## Preview first

```sh
oxiclean --all --dry-run
oxiclean --dev --dry-run
oxiclean --full --dry-run
oxiclean --projects-root "$HOME/Code" --projects-min-age 14 --dry-run
```

Review the selected paths and actions before removing `--dry-run`. `--all`
selects system cleanup; project artifacts, development caches, Docker, and TRIM
require their own explicit selection.
`--full` selects everything `--all` does plus development caches, Docker and
TRIM, all in `--deep` mode. Add `--projects-root DIR` to include project
artifacts. The usual confirmation prompts still apply.

Where oxiclean prints file names or a tool's output itself, control characters
show as escapes such as `\u{1b}` and cannot act on your terminal; they are
dropped from release notes. Tools that `--verbose` lets write to the terminal
directly are not filtered.

## Choose what to clean

| Selection | Scope |
| --- | --- |
| `--cache` | User cache entries unchanged for 3 days (24 hours with `--deep`), with protected and tool-specific roots excluded |
| `--packages`, `--orphans`, `--aur` | Detected package-manager cache, orphan packages, or Arch helper cache |
| `--flatpak`, `--snap` | Unused Flatpak runtimes/cache (in `/var/tmp`, only `flatpak-cache-*` directories) or disabled Snap revisions/cache |
| `--journal`, `--trash`, `--coredumps` | Journal retention, user trash, or saved crash reports |
| `--tmp` | Native cleanup of stale files and empty directories in `/tmp` and orphaned `~/.tmpXXXXXX` temporary files (24-hour threshold), and in `/var/tmp` (3-day threshold, 24 hours with `--deep`) |
| `--dev` | Guarded development-tool caches; expensive downloads require `--deep` |
| `--projects-root DIR` | Rebuildable project artifacts older than 7 whole days by default, or in clean Git worktrees already merged into the default branch; idle, clean, merged linked worktrees are removed whole |
| `--docker` | Stopped containers, unused networks, dangling images and unused images created more than 30 days ago (every unused image with `--deep`), build cache, and all unused volumes including named volumes and their data |
| `--trim` | SSD/NVMe TRIM for fstab-listed mounts; requires root |

Package-manager detection covers Arch, Debian/Ubuntu, Fedora/RHEL, openSUSE,
Gentoo, Void, Alpine, Solus, Clear Linux, and NixOS families. Available tools
and read-only system detection determine which actions can run. Unknown
distributions can still use applicable universal cleanup operations. OSTree
cleanup preserves pending and rollback deployments.
Collecting your own user's Nix garbage uses the Nix found on your `PATH`.
On openSUSE, `--orphans` removes exactly the packages it lists from
`zypper packages --unneeded`; software from removed repositories is kept.
On Gentoo without `eclean`, `--packages` can only remove every file in
`DISTDIR`, including ones fetched by hand, so it asks first or needs `--deep`;
`--yes` alone keeps them.
Leftovers of failed builds in the Portage build directory are removed only when
root finds no process whose command line mentions `emerge`; if that cannot be
answered, the directory is left alone with a warning.

`--docker` runs `docker system prune -f` and
`docker image prune -a -f --filter until=720h`, then `docker volume prune -a -f`.
With `--deep`, `docker system prune -a -f` replaces the first two commands.
Confirmation is required; `--yes` approves it, including in JSON mode. Volumes
released by removing stopped containers are eligible for pruning. Volume
pruning requires Docker API 1.42 or newer.

Common previews:

```sh
oxiclean --cache --trash --dry-run
oxiclean --cache --keep mozilla:chromium --dry-run
oxiclean --all --skip journal,trash --dry-run
oxiclean --dev --deep --dry-run
oxiclean --docker --dry-run
oxiclean --all --dry-run --json
```

System tools, `sudo` and `doas` are only run from system directories, including
`/run/wrappers/bin` and `/run/current-system/sw/bin` on NixOS. An AUR helper
installed elsewhere keeps its cache but is not run; aura, which is cleaned by
hand, is. Empty and relative `PATH` entries are ignored.

Run oxiclean as yourself; it asks for `sudo` where a step needs it. When it is
started as root, it runs tools found through `PATH` only from directories that
only root can change, and removes the environment variables that make a program
load code from somewhere else (`LD_PRELOAD`, `PYTHONPATH` and the like). It says
what it left out or removed. If `$HOME` is then not root's alone (`sudo -E`, or
a sudoers file that keeps `HOME`), `--cache`, `--trash`, `--dev`, `--aur` and
`--flatpak` are not run and the run fails; run them as that user.

`--cache` also keeps model weights (Hugging Face, torch, whisper) and
application data stored there: JetBrains and Android Studio (`~/.cache/Google`)
Local History, and Vim's swap, undo and backup files. A dry run names the ten
biggest entries that would go.

To keep more of the cache, name entries with `--keep`, or in `OXICLEAN_KEEP`
for every run. Entries are separated by `:` and are names in the cache directory
(`mozilla`) or paths (`~/.cache/mozilla`); a path inside an entry keeps the whole
entry, and there are no patterns. The flag and the variable add up and only add
to what is kept anyway. A run says what it kept because of them, and nothing for
a name that is not in the cache. An entry with `..` in it, `~name` or a bare `.`
ends the run with status 2 before anything is removed. Naming the cache directory
itself cleans nothing. `--keep` is an error where the cache is not cleaned, the
variable is not read there, and neither affects what `--dev` or `--aur` cleans.
`sudo` usually drops `OXICLEAN_KEEP`, so run oxiclean as yourself.

A cache directory is only emptied if it is yours and plainly a cache. Home,
system directories, `~/.config`, `~/.local/share`, `~/.ssh`, Documents,
Downloads and the like, and the directories the XDG config, data, state and
runtime variables name are refused. So is a directory outside your home that
others can write to. If `XDG_CACHE_HOME` moves the user cache somewhere else,
`--cache` asks before cleaning it, or needs `--yes` (always with `--json`).

Read-only directories inside what is being removed, as in Go's module cache,
are made writable first. What another user owns and you cannot remove, such as
a directory left in your cache by `sudo`, is kept and not counted (`--verbose`
names it). Anything else that cannot be removed is reported and fails the run.

What is mounted inside a cache or temporary directory is neither measured nor
removed, bind mounts included. A system cache with something mounted inside it
is left alone, and nothing is removed if the list of mounts cannot be read.

Sizes are the disk space files occupy, not their length. A file with several
hard links counts only when all of them are being removed, so a pnpm store that
projects link into is worth less than it looks.

`--skip` leaves names, separated by commas, out of a run. With `--all` or
`--full` they are operations: `cache`, `packages`, `orphans`, `aur`, `flatpak`,
`snap`, `journal`, `trash`, `coredumps`, and `tmp`, plus `dev`, `docker` and
`trim` with `--full`. With `--dev` or `--full` they are development tools: `npm`
(npx included), `yarn`, `bun`, `corepack`, `pnpm`, `aube`, `deno`, `codex`,
`t3`, `claude`, `opencode`, `gh`, `mise`, `pip`, `uv`, `pipenv`, `poetry`,
`conda`, `ccache`, `nuget`, `cargo`, `rustup`, `go`, `golangci-lint`, `gem`,
`composer`, `gradle`, and `maven`. `--dev` does not look at or start a tool that
is left out, and `--cache` still spares its cache.

`OXICLEAN_SKIP` takes the same names for every run, and adds to the flag; a run
says what it left out. On the command line a name has to suit the run, while the
variable's names that do not are passed over, so `OXICLEAN_SKIP=aur,uv` works
with both `--all` and `--dev`. It never removes an operation you name without
`--all` or `--full`. An unknown name, in either, ends the run with status 2
before anything is removed. If everything is left out, the run says so and exits
with status 1.
`--deep` permits more aggressive cleanup and redownload costs; `--yes` skips
ordinary confirmation prompts. Neither should be added to an unattended command
until you understand the selected actions.

## Development caches and projects

Development-cache cleanup uses tool commands where appropriate and validates
roots before direct deletion. It protects installed Cargo binaries, Poetry
virtual environments, model weights, and other persistent state. pnpm store
maintenance uses `pnpm store prune` rather than deleting the store directory,
and aube uses `aube store prune`. Tool versions no mise config selects are
removed with `mise prune --tools`, except tools whose install is a link to files
another installer owns, such as Rust toolchains. Superseded Codex daemon, T3 runtime, local T3
builds (`~/.t3code/builds`), and Claude Code releases are removed when nothing runs from them and the tool no
longer points at them. OpenCode undo snapshots are removed once their project
directory is gone or after 30 days without a new snapshot. Older cached versions
of a package in the bun install cache are removed while bun is not running,
keeping the newest version of each package; `--deep` clears the whole cache.
The Go build cache (`GOCACHE`) is cleared with `go clean -cache` while no `go`
process is running; otherwise only entries unused for 24 hours are removed. When
`GOCACHE` is set, the default `~/.cache/go-build` is cleaned the same way.
With `--deep`, pinned Rust toolchains (`1.95.0`, `1.95`) that are not the
default, an override, or selected for the current directory are removed with
`rustup toolchain uninstall`; `stable`, `beta` and `nightly` toolchains are
kept, and nothing is removed if any rustup probe fails.
The ccache cache and old Ruby
gem versions also need `--deep`. In the Maven repository `--deep` removes only
versions whose `_remote.repositories` record names a repository for every file;
what `mvn install` put there, and anything of unknown origin, is kept. For Deno only downloads and builds are removed;
the localStorage and KV data of your scripts stay. Some caches are
skipped while their owning tools are running.

Project cleanup recognizes build markers for Cargo, Node, Python, .NET,
Composer, Gradle, Terragrunt, Terraform/OpenTofu, Dart, Zig, Swift, CocoaPods
(`Pods` holding a `Manifest.lock`, owned by a `Podfile`), VS Code extension test
downloads (`.vscode-test` holding a `vscode-*` build, owned by a `package.json`),
CMake, Meson, and Laravel logs.
For Terraform and OpenTofu only a module's `.terraform/providers` downloads are
removed (`terraform init` restores them); state, `modules/` and the rest of
`.terraform` are kept. For a Laravel project (`artisan` beside `composer.json`)
only `storage/logs/*.log` files older than the minimum age are removed one by
one, skipping Git-tracked files and symlinks; the directory and its other
contents stay. It checks
staleness, ownership, Git tracking, generated shape, and mount boundaries.
Artifacts in a clean linked Git worktree whose commit is already on the
default branch are removed regardless of age. The worktree itself is removed
with `git worktree remove` (never `--force`, branches are kept) once it is
unlocked, clean, owned by you, unused by any running process, and idle for the
minimum age; its artifacts are then not listed separately. If Git refuses, the
worktree is preserved and reported.
Uncertain candidates are preserved and an incomplete scan exits with failure.
This operation never escalates privileges.

## Output and troubleshooting

`--doctor` shows what OxiClean finds on this machine, without cleaning anything.
Run it when a step is skipped and you don't know why, or before you report a
problem:

```sh
oxiclean --doctor
oxiclean --doctor --json
```

It lists the detected distribution and package manager, whether it runs as root
or would use `sudo` or `doas`, which of the programs a cleanup starts it can
find and where, whether `--cache` would use your cache directory or refuse it,
which variables that move a cache are set, and what each entry of
`OXICLEAN_KEEP` and `OXICLEAN_SKIP` comes to. Nothing is changed and no password
is asked for; the only programs it starts are the package-ownership queries that
`--update` makes. Paths below your home directory are shown as `~` and the
variables that move a cache are listed by name, so check the rest before you
paste the output into a bug report. `--doctor` goes with no other flag but
`--json`.

`--json` emits one JSON object on stdout and suppresses prompts and helper
chatter. Destructive confirmations are declined unless the required options
are supplied. `--update` cannot be combined with JSON output. `--quiet`
reduces informational output, including the system description; `--verbose`
shows helper output in human mode.

The exit status is 0 when every step did what it was asked and 1 when any step
reported a failure, including an incomplete project scan; an unusable command
line exits with 2. The JSON object carries `schema`, `status` (`ok` or `error`)
and `errors`, a list of `{"operation", "message"}`. Project scan details stay
under `projects`.

The .NET SDK's first-run setup (banner, telemetry, development certificate,
`PATH` edit and workload check) is switched off for the `dotnet` commands
OxiClean runs, unless your environment already sets the variable.

If an operation skips a path, check its explanation before changing permissions
or adding privileges. Unknown ownership, active tools, protected roots, and
read-only mounts can deliberately prevent cleanup. A failed helper's stderr is
reported; use `--verbose` to investigate further.

Use `oxiclean --help` for the complete flag reference. To generate completions:

```sh
oxiclean --generate-completion bash > oxiclean.bash
```

Other supported shells are zsh, fish, elvish, nu, and powershell.

## Development

With [mise](https://mise.jdx.dev/) installed:

```sh
mise trust && mise install
mise run setup              # fetch dependencies and install Git hooks
mise run build              # release binary
mise run test               # Rust tests and shell contract tests
mise run check              # lint and format checks
mise run fix                # apply automatic fixes
mise run run -- --help      # run from source
mise run install            # install into Cargo's bin directory
```

When trying changes by hand, use `--dry-run`; the other modes delete files.

Releases are automated with [release-please](https://github.com/googleapis/release-please)
and [GoReleaser](https://goreleaser.com). Write [Conventional
Commits](https://www.conventionalcommits.org); release-please keeps a release
pull request that bumps `Cargo.toml`, `Cargo.lock`, and `PKGBUILD`. Merging it
tags the release, and the release workflow publishes GNU and musl binaries for
x86_64 and aarch64. `.goreleaser.yaml` builds every target with `cargo zigbuild`;
asset names are the contract `install.sh` and `src/update.rs` rely on.

[CHANGELOG.md](CHANGELOG.md) tracks changes. Report issues at
[auron-labs/oxiclean](https://github.com/auron-labs/oxiclean/issues).
Report vulnerabilities privately, as [SECURITY.md](SECURITY.md) describes.

## License and attribution

MIT licensed; see [LICENSE](LICENSE). Forked from
[croaky-fx/oxiclean](https://github.com/croaky-fx/oxiclean).
