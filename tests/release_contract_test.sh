#!/bin/sh
set -eu
LC_ALL=C
export LC_ALL

fail() {
    printf 'release contract: %s\n' "$1" >&2
    exit 1
}

check_artifact() {
    name=$1
    path=$2
    case "$path" in
    /*) ;;
    *) path="./$path" ;;
    esac
    arch=${name#oxiclean-}
    arch=${arch%%-linux-*}
    libc=${name##*-}

    [ "${path##*/}" = "$name" ] || fail "basename does not match $name"
    [ -f "$path" ] && [ -x "$path" ] || fail "missing or non-executable artifact: $path"
    magic=$(od -An -tx1 -N4 "$path") || fail "cannot inspect $path"
    [ "$magic" = ' 7f 45 4c 46' ] || fail "not ELF: $path"

    header=$(readelf -h "$path") || fail "cannot read ELF header: $path"
    program=$(readelf -l -W "$path") || fail "cannot read program headers: $path"
    dynamic=$(readelf -d -W "$path") || fail "cannot read dynamic section: $path"
    printf '%s\n' "$header" | grep -Eq '^[[:space:]]*Type:[[:space:]]*(EXEC|DYN)[[:space:]]' || fail "not an executable ELF: $path"
    printf '%s\n' "$program" | grep -Eq '^[[:space:]]*LOAD[[:space:]]' || fail "missing ELF load segment: $path"
    machine=$(printf '%s\n' "$header" | sed -n 's/^[[:space:]]*Machine:[[:space:]]*//p')
    case "$arch" in
    x86_64)
        expected_machine='Advanced Micro Devices X86-64'
        gnu_loader='/ld-linux-x86-64.so.2'
        musl_loader='/ld-musl-x86_64.so.1'
        ;;
    aarch64)
        expected_machine='AArch64'
        gnu_loader='/ld-linux-aarch64.so.1'
        musl_loader='/ld-musl-aarch64.so.1'
        ;;
    esac
    [ "$machine" = "$expected_machine" ] || fail "wrong ELF machine for $name: $machine"

    interpreter=$(printf '%s\n' "$program" | sed -n 's/.*\[Requesting program interpreter: \([^]]*\)\].*/\1/p')
    needed=$(printf '%s\n' "$dynamic" | grep 'Shared library:' || true)
    case "$libc" in
    gnu)
        case "$interpreter" in
        *"$gnu_loader") ;;
        *) fail "wrong GNU interpreter for $name: $interpreter" ;;
        esac
        printf '%s\n' "$needed" | grep -Fq 'Shared library: [libc.so.6]' || fail "missing GNU libc dependency: $name"
        ;;
    musl)
        case "$interpreter" in
        '')
            [ -z "$needed" ] || fail "static musl artifact has shared dependencies: $name"
            notes=$(readelf -n "$path") || fail "cannot read ELF notes: $path"
            if printf '%s\n' "$notes" | grep -Fq 'NT_GNU_ABI_TAG'; then
                fail "GNU ABI tag in musl artifact: $name"
            fi
            ;;
        *"$musl_loader") ;;
        *) fail "wrong musl interpreter for $name: $interpreter" ;;
        esac
        if printf '%s\n' "$needed" | grep -Fq 'Shared library: [libc.so.6]'; then
            fail "GNU libc dependency in musl artifact: $name"
        fi
        ;;
    esac

    if [ "$arch" = "$(uname -m)" ]; then
        output=$("$path" --version) || fail "cannot execute $name --version"
        [ "$output" = "oxiclean $version" ] || fail "wrong version for $name: $output"
    else
        printf 'Skipping execution of cross-architecture artifact %s (metadata checked)\n' "$name"
    fi
    printf 'Validated %s\n' "$name"
}

[ "$#" -ge 2 ] || fail 'usage: sh tests/release_contract_test.sh VERSION NAME=PATH [NAME=PATH ...]'
version=$1
case "$version" in
'' | v*) fail 'VERSION must be nonempty and omit the leading v' ;;
esac
shift
seen=' '
for pair; do
    case "$pair" in
    *=*)
        name=${pair%%=*}
        path=${pair#*=}
        ;;
    *) fail "expected NAME=PATH: $pair" ;;
    esac
    case "$name" in
    oxiclean-x86_64-linux-gnu | oxiclean-x86_64-linux-musl | oxiclean-aarch64-linux-gnu | oxiclean-aarch64-linux-musl) ;;
    *) fail "unknown artifact name: $name" ;;
    esac
    [ -n "$path" ] || fail "empty path for $name"
    case "$seen" in
    *" $name "*) fail "duplicate artifact name: $name" ;;
    esac
    seen="$seen$name "
    check_artifact "$name" "$path"
done
