#!/bin/sh
set -eu

root=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
checker="$root/tests/release_contract_test.sh"

fail() {
    printf 'release self-test: %s\n' "$1" >&2
    exit 1
}

expect_failure() {
    label=$1
    shift
    if sh "$checker" "$@" >"$tmp/output" 2>&1; then
        fail "$label passed unexpectedly"
    fi
    printf 'Rejected %s\n' "$label"
}

[ "$#" -eq 3 ] || fail 'usage: sh tests/release_contract_self_test.sh VERSION GNU_NAME=PATH MUSL_NAME=PATH'
version=$1
gnu_source=${2#*=}
musl_source=${3#*=}
[ "$2" != "$gnu_source" ] && [ "$3" != "$musl_source" ] || fail 'expected NAME=PATH pairs'
[ "${2%%=*}" = oxiclean-x86_64-linux-gnu ] || fail 'expected x86_64 GNU artifact first'
[ "${3%%=*}" = oxiclean-x86_64-linux-musl ] || fail 'expected x86_64 musl artifact second'

tmp=$(mktemp -d "${TMPDIR:-/tmp}/oxiclean-release-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
gnu="$tmp/oxiclean-x86_64-linux-gnu"
musl="$tmp/oxiclean-x86_64-linux-musl"
cp "$gnu_source" "$gnu" || fail 'missing GNU source artifact'
cp "$musl_source" "$musl" || fail 'missing musl source artifact'
[ -x "$gnu" ] && [ -x "$musl" ] || fail 'source artifacts are not executable'

sh "$checker" "$version" "oxiclean-x86_64-linux-gnu=$gnu"
sh "$checker" "$version" "oxiclean-x86_64-linux-musl=$musl"
sh "$checker" "$version" "oxiclean-x86_64-linux-gnu=$gnu" "oxiclean-x86_64-linux-musl=$musl"

# A bare NAME=NAME must execute the inspected file, not a same-named PATH entry.
mkdir "$tmp/hostile"
cat >"$tmp/hostile/oxiclean-x86_64-linux-gnu" <<'EOF'
#!/bin/sh
printf 'invoked\n' >"$RELEASE_TEST_MARKER"
printf 'oxiclean %s\n' "$RELEASE_TEST_VERSION"
EOF
chmod +x "$tmp/hostile/oxiclean-x86_64-linux-gnu"
export RELEASE_TEST_MARKER="$tmp/path-stub-ran" RELEASE_TEST_VERSION="$version"
(
    cd "$tmp"
    PATH="$tmp/hostile:$PATH" sh "$checker" "$version" oxiclean-x86_64-linux-gnu=oxiclean-x86_64-linux-gnu
) || fail 'bare relative artifact did not validate'
[ ! -e "$RELEASE_TEST_MARKER" ] || fail 'checker executed the PATH stub instead of the inspected artifact'

expect_failure 'no args'
expect_failure 'unknown name' "$version" "oxiclean-unsupported-linux-gnu=$gnu"
expect_failure 'duplicate name' "$version" "oxiclean-x86_64-linux-gnu=$gnu" "oxiclean-x86_64-linux-gnu=$gnu"
expect_failure 'basename mismatch' "$version" "oxiclean-x86_64-linux-musl=$gnu"
expect_failure 'missing file' "$version" "oxiclean-x86_64-linux-gnu=$tmp/absent/oxiclean-x86_64-linux-gnu"
mkdir "$tmp/unexecutable"
cp "$gnu" "$tmp/unexecutable/oxiclean-x86_64-linux-gnu"
chmod -x "$tmp/unexecutable/oxiclean-x86_64-linux-gnu"
expect_failure 'non-executable mode' "$version" "oxiclean-x86_64-linux-gnu=$tmp/unexecutable/oxiclean-x86_64-linux-gnu"
mkdir "$tmp/nonelf"
printf 'not an ELF\n' >"$tmp/nonelf/oxiclean-x86_64-linux-gnu"
chmod +x "$tmp/nonelf/oxiclean-x86_64-linux-gnu"
expect_failure 'non-ELF content' "$version" "oxiclean-x86_64-linux-gnu=$tmp/nonelf/oxiclean-x86_64-linux-gnu"
expect_failure 'wrong expected version' '0.0.0' "oxiclean-x86_64-linux-gnu=$gnu"
mkdir "$tmp/mislabeled"
cp "$gnu" "$tmp/mislabeled/oxiclean-x86_64-linux-musl"
expect_failure 'GNU/musl mislabel' "$version" "oxiclean-x86_64-linux-musl=$tmp/mislabeled/oxiclean-x86_64-linux-musl"

# glibc's static startup leaves an ABI tag even after ordinary symbol stripping.
command -v gcc >/dev/null 2>&1 || fail 'gcc is required for the static GNU fixture'
mkdir "$tmp/static-gnu"
cat >"$tmp/static-gnu/version.c" <<'EOF'
#include <stdio.h>
#include <stdlib.h>
int main(void) {
    const char *version = getenv("RELEASE_TEST_VERSION");
    if (!version) return 1;
    printf("oxiclean %s\n", version);
    return 0;
}
EOF
static_gnu="$tmp/static-gnu/oxiclean-x86_64-linux-musl"
gcc -static -s -o "$static_gnu" "$tmp/static-gnu/version.c" || fail 'cannot build static GNU fixture'
readelf -n "$static_gnu" | grep -Fq 'NT_GNU_ABI_TAG' || fail 'static GNU fixture lacks its ABI tag'
[ "$("$static_gnu" --version)" = "oxiclean $version" ] || fail 'static GNU fixture has wrong version'
expect_failure 'static GNU mislabeled musl' "$version" "oxiclean-x86_64-linux-musl=$static_gnu"
grep -q 'GNU ABI tag' "$tmp/output" || fail 'static GNU fixture was not rejected by libc metadata'

mkdir "$tmp/wrong-machine"
wrong="$tmp/wrong-machine/oxiclean-x86_64-linux-gnu"
cp "$gnu" "$wrong"
# ELF e_machine is the little-endian two-byte field at offset 18; 183 is AArch64.
printf '\267\000' | dd of="$wrong" bs=1 seek=18 conv=notrunc 2>/dev/null
[ "$(readelf -h "$wrong" | sed -n 's/^[[:space:]]*Machine:[[:space:]]*//p')" = AArch64 ] || fail 'wrong-machine fixture was not patched'
expect_failure 'wrong ELF machine' "$version" "oxiclean-x86_64-linux-gnu=$wrong"
grep -q 'wrong ELF machine' "$tmp/output" || fail 'wrong-machine rejection did not inspect architecture'

printf 'Release contract self-test passed: two valid artifacts, eleven negative cases\n'
