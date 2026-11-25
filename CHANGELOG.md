# Changelog

For earlier release history and the comparison baseline, see [UPSTREAM.md](UPSTREAM.md).

## Unreleased

- Add opt-in stale project-artifact cleanup across supported build ecosystems.
- Add native stale temporary-file cleanup and explicit Docker cache cleanup.
- Extend development-cache coverage and tighten root, process, and deep-mode guards.
- Honor XDG trash roots and reuse validated deletion measurements.
- Add explicitly consented OpenCode V2.0.29 conversation maintenance with retained recovery backups.
- Harden installer resolution, self-update staging and replacement, and JSON output ownership.
- Add installer, release artifact, and guarded distro smoke regression checks.
- Rewrite repository documentation and CI/release configuration.
- Point installation, self-update, and packaging at auron-labs/oxiclean.
- Decline every destructive confirmation in `--json` mode unless `--yes` is given, as documented; orphan removal and `--dev --deep` re-download prompts no longer auto-approve.
- Limit the Flatpak `/var/tmp` sweep to top-level `flatpak-cache-*` entries, count the bytes it frees, and report when it fails.
- Detect AUR helpers, Flatpak and Snap only in the trusted directories commands run from; a tool that is only in `~/.local/bin` is no longer reported as detected.
- Report failures of `apk cache clean`, Flatpak unused-runtime removal and `eclean packages` instead of printing success.
- Print "Package cache freed" and "Nix store freed" in `--quiet` runs.
- Resolve Flatpak's user data under `XDG_DATA_HOME`, ignoring relative values as the XDG specification requires.
- Fix `--tmp` on aarch64, where directory opens used x86 flag values.
- Count Docker reclaimed space of 1 TB or more instead of reporting 0.
- Run the full Nix garbage collection (multi-user check, HDD guard, profile history) on NixOS too.
- Credit Snap, Portage, core-dump and Apport bytes only when their privileged delete succeeds.
- Show `--dev` rows for owner-cleaned tools only when the tool is installed, so "Will clean now" matches what is cleaned.
- Keep every cache `--dev` manages, including relocated uv, pip, Deno, ccache, Go and Composer caches, out of the `--cache` wipe.
- Match mount points containing spaces when detecting read-only roots and disk type.
- Reject `/usr/share`, `/usr/include`, `/usr/lib64`, `/usr/libexec` and `/lib32` as `--projects-root`.
- Require the exact version when self-update verifies a downloaded binary, and time out a hung self-check.
