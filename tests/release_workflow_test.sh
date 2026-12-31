#!/bin/sh
# shellcheck disable=SC2016 # Check literal GitHub Actions and template expansions.
set -eu

cd "$(dirname "$0")/.."
workflow=.github/workflows/release.yml

fail() {
	printf 'release workflow: %s\n' "$1" >&2
	exit 1
}

has() {
	grep -Fq -- "$2" "$1" || fail "missing $2 in $1"
}

[ -s "$workflow" ] || fail "missing $workflow"

# Releasing is delegated to release-actions, pinned like every other action.
line=$(grep -F 'uses: auron-labs/release-actions/.github/workflows/release.yml@' "$workflow") ||
	fail 'release-actions is not called'
ref=${line##*@}
printf '%s\n' "$ref" | grep -Eq '^[0-9a-f]{40}( #.*)?$' || fail 'release-actions must be pinned to a commit'
has "$workflow" 'packager: goreleaser'
has "$workflow" 'setup: mise'
has "$workflow" 'runs-on: ubuntu-24.04'
has "$workflow" 'branches: [main]'
has "$workflow" 'contents: write'
has "$workflow" 'issues: write'
has "$workflow" 'pull-requests: write'
has "$workflow" 'APP_ID: ${{ secrets.APP_ID }}'
has "$workflow" 'APP_PRIVATE_KEY: ${{ secrets.APP_PRIVATE_KEY }}'

# release-please owns the version bump in every versioned file.
has release-please-config.json '"release-type": "rust"'
has release-please-config.json '"draft": true'
has release-please-config.json '"force-tag-creation": true'
has release-please-config.json '"path": "PKGBUILD"'

version=$(sed -n '/^\[package\]/,/^\[/s/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || fail 'missing package version'
manifest=$(sed -n 's/.*: *"\([0-9][^"]*\)".*/\1/p' .release-please-manifest.json)
[ "$version" = "$manifest" ] || fail "manifest $manifest differs from Cargo.toml $version"
pkgver=$(sed -n 's/^pkgver=\([^ ]*\).*/\1/p' PKGBUILD)
[ "$version" = "$pkgver" ] || fail "PKGBUILD $pkgver differs from Cargo.toml $version"
grep -Eq '^pkgver=.*# x-release-please-version' PKGBUILD || fail 'PKGBUILD pkgver is not marked for release-please'

# GoReleaser uploads bare binaries named for install.sh and src/update.rs.
has .goreleaser.yaml 'formats: [binary]'
has .goreleaser.yaml 'draft: true'
has .goreleaser.yaml 'use_existing_draft: true'
has .goreleaser.yaml 'mode: keep-existing'
grep -Fxq "    name_template: 'oxiclean-{{ replace .Target \"-unknown-linux-\" \"-linux-\" }}'" .goreleaser.yaml ||
	fail 'unexpected asset name template'
has .goreleaser.yaml "post: 'sh tests/release_artifact_check.sh"
[ -x tests/release_artifact_check.sh ] || fail 'missing release artifact check'
targets=$(grep -c '^      - [a-z0-9_]*-unknown-linux-' .goreleaser.yaml || true)
[ "$targets" -eq 4 ] || fail 'expected four Linux targets'
for arch in x86_64 aarch64; do
	for libc in gnu musl; do
		grep -Fxq "      - $arch-unknown-linux-$libc" .goreleaser.yaml || fail "missing target $arch-unknown-linux-$libc"
		grep -Fq "\"oxiclean-$arch-linux-$libc\"" src/update.rs || fail "src/update.rs does not select oxiclean-$arch-linux-$libc"
	done
done

printf 'Release workflow, version files, and asset contract tests passed\n'
