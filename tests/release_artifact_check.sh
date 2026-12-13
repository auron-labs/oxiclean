#!/bin/sh
# GoReleaser post-build hook: validate the ELF contract under the name the
# release publishes, since GoReleaser builds the binary as plain "oxiclean".
set -eu

[ "$#" -eq 3 ] || {
	printf 'usage: %s PATH TARGET VERSION\n' "$0" >&2
	exit 2
}
path=$1
target=$2
version=$3

# Snapshots and prereleases carry a suffix the binary's Cargo version lacks.
case "$version" in
*-*) exit 0 ;;
esac

name="oxiclean-$(printf '%s\n' "$target" | sed 's/-unknown-linux-/-linux-/')"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/oxiclean-release-check.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
cp "$path" "$tmp/$name"
chmod +x "$tmp/$name"
sh tests/release_contract_test.sh "$version" "$name=$tmp/$name"
