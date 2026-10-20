#!/bin/sh
# shellcheck disable=SC2016 # Check literal GitHub Actions and shell expansions in workflow source.
set -eu

cd "$(dirname "$0")/.."
workflow=${1:-.github/workflows/release.yml}
tmp=$(mktemp -d "${TMPDIR:-/tmp}/oxiclean-workflow-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM

fail() {
	printf 'release workflow: %s\n' "$1" >&2
	exit 1
}

job() {
	awk -v name="$1" '
        $0 == "  " name ":" { inside = 1; next }
        inside && /^  [a-zA-Z_-]+:$/ { exit }
        inside { print }
    ' "$workflow"
}

has() {
	grep -Fq -- "$2" "$1" || fail "missing $2 in $1"
}

job validate >"$tmp/validate"
job build >"$tmp/build"
job contract >"$tmp/contract"
job release >"$tmp/release"
[ -s "$tmp/validate" ] && [ -s "$tmp/build" ] && [ -s "$tmp/contract" ] && [ -s "$tmp/release" ] || fail 'missing job'

# Execute the workflow's validation step, not a copy of its version rules.
awk '
    /^      - id: version$/ { step = 1; next }
    step && /^        run: \|$/ { script = 1; next }
    script && /^          / { sub(/^          /, ""); print; next }
    script { exit }
' "$tmp/validate" >"$tmp/version.sh"
[ -s "$tmp/version.sh" ] || fail 'missing version validation script'
has "$tmp/version.sh" 'VERSION=${GITHUB_REF_NAME#v}'
has "$tmp/version.sh" 'cargo metadata --locked --no-deps --format-version 1'
has "$tmp/version.sh" 'PKG_VERSION=$(sed'
has "$tmp/version.sh" '[ "$VERSION" != "$PKG_VERSION" ]'
package_version=$(sed -n '/^\[package\]/,/^\[/s/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)
[ -n "$package_version" ] || fail 'missing package version'
GITHUB_REF_NAME="v$package_version" GITHUB_OUTPUT="$tmp/output" sh "$tmp/version.sh" || fail 'matching tag rejected'
[ "$(cat "$tmp/output")" = "version=$package_version" ] || fail 'version output differs from package version'
for tag in v0.0.0 v1.2 v01.2.3 not-a-tag; do
	if GITHUB_REF_NAME="$tag" GITHUB_OUTPUT="$tmp/output" sh "$tmp/version.sh" >"$tmp/log" 2>&1; then
		fail "accepted invalid or mismatched tag: $tag"
	fi
done

mkdir -p "$tmp/package/src"
cp Cargo.toml Cargo.lock PKGBUILD "$tmp/package/"
printf 'fn main() {}\n' >"$tmp/package/src/main.rs"
(
	cd "$tmp/package"
	GITHUB_REF_NAME="v$package_version" GITHUB_OUTPUT="$tmp/output" sh "$tmp/version.sh"
) || fail 'matching packaging fixture rejected'
printf 'pkgver=0.0.0\n' >"$tmp/package/PKGBUILD"
if (
	cd "$tmp/package"
	GITHUB_REF_NAME="v$package_version" GITHUB_OUTPUT="$tmp/output" sh "$tmp/version.sh"
) >"$tmp/log" 2>&1; then
	fail 'accepted PKGBUILD version mismatch'
fi

has "$tmp/build" 'needs: validate'
has "$tmp/validate" 'needs: checks'
has "$workflow" 'uses: ./.github/workflows/ci.yml'
has "$tmp/build" 'runs-on: ${{ matrix.runner }}'
has "$tmp/build" 'cargo build --locked --release'
has "$tmp/build" 'VERSION: ${{ needs.validate.outputs.version }}'
has "$tmp/contract" 'needs: [validate, build]'
has "$tmp/contract" 'VERSION: ${{ needs.validate.outputs.version }}'
has "$tmp/release" 'needs: contract'
has "$tmp/build" 'sh tests/release_contract_test.sh "$VERSION" "${{ matrix.name }}=${{ matrix.name }}"'
has "$tmp/contract" 'chmod +x artifacts/oxiclean-*/oxiclean-*'
has "$tmp/contract" 'sh tests/release_contract_test.sh "$VERSION"'
has "$tmp/release" 'gh release create "$GITHUB_REF_NAME" "$@"'
has "$tmp/release" 'GH_REPO: ${{ github.repository }}'
[ "$(grep -c 'sh tests/release_contract_test.sh' "$tmp/contract")" -eq 1 ] || fail 'aggregate must make one checker call'
[ "$(grep -c '^          - target:' "$tmp/build")" -eq 4 ] || fail 'matrix must contain four targets'
[ "$(grep -c 'runner: ubuntu-24.04-arm' "$tmp/build")" -eq 2 ] || fail 'ARM artifacts must build natively'

awk '/^      - run: cargo build / { build = NR }
     /^      - run: cp target\// { copy = NR }
     /sh tests\/release_contract_test.sh/ { check = NR }
     /uses: actions\/upload-artifact@/ { upload = NR }
     END { exit !(build && copy > build && check > copy && upload > check) }' "$tmp/build" || fail 'build/copy/check/upload order'
awk '/uses: actions\/download-artifact@/ { download = NR }
     /chmod \+x artifacts\// { mode = NR }
     /sh tests\/release_contract_test.sh/ { check = NR }
     END { exit !(download && mode > download && check > mode) }' "$tmp/contract" || fail 'download/mode/aggregate check order'

for arch in x86_64 aarch64; do
	for libc in gnu musl; do
		name="oxiclean-$arch-linux-$libc"
		[ "$(grep -Fc "name: $name" "$tmp/build")" -eq 1 ] || fail "matrix must include $name exactly once"
		[ "$(grep -Fc "$name=artifacts/$name/$name" "$tmp/contract")" -eq 1 ] || fail "aggregate must check $name exactly once"
		[ "$(grep -Fc "artifacts/$name/$name" "$tmp/release")" -eq 1 ] || fail "release must publish $name exactly once"
	done
done

has "$workflow" '  contents: read'
has "$tmp/release" '      contents: write'
[ "$(grep -c 'contents: write' "$workflow")" -eq 1 ] || fail 'only publication may write contents'

# Exercise the publication arguments with a stub, never a live release.
awk '
    /^      - name: Publish release$/ { step = 1; next }
    step && /^        run: \|$/ { script = 1; next }
    script && /^          / { sub(/^          /, ""); print; next }
    script { exit }
' "$tmp/release" >"$tmp/publish.sh"
[ -s "$tmp/publish.sh" ] || fail 'missing publication script'
cat >"$tmp/gh" <<'EOF'
#!/bin/sh
printf '%s\n' "$@" >"$TEST_GH_ARGS"
EOF
chmod +x "$tmp/gh"
for tag in v1.9.0 v1.9.0-rc.1; do
	PATH="$tmp:$PATH" TEST_GH_ARGS="$tmp/args" GITHUB_REF_NAME="$tag" sh "$tmp/publish.sh"
	has "$tmp/args" "$tag"
	has "$tmp/args" '--verify-tag'
	has "$tmp/args" '--generate-notes'
	if [ "$tag" = v1.9.0-rc.1 ]; then
		has "$tmp/args" '--prerelease'
	elif grep -Fq -- '--prerelease' "$tmp/args"; then
		fail 'stable tag marked as prerelease'
	fi
	[ "$(grep -c '^artifacts/' "$tmp/args")" -eq 4 ] || fail 'publication must include four assets'
done

printf 'Release version, CI gate, native matrix, artifact contracts, permissions, and publication argument tests passed\n'
