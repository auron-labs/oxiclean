#!/bin/sh
set -eu

cd "$(dirname "$0")/../.."
sh tests/distro-smoke/static_check.sh >/dev/null
# shellcheck disable=SC1091
. tests/distro-smoke/images.env

fail() {
    echo "distro-smoke: $*" >&2
    exit 1
}

[ "$#" -ge 2 ] || fail 'usage: run.sh [--probe|void|alpine|opensuse] <gnu-binary> <musl-binary>'
case "$#:$1" in
2:*)
    mode=all
    gnu_path=$1
    musl_path=$2
    ;;
3:--probe | 3:void | 3:alpine | 3:opensuse)
    mode=$1
    gnu_path=$2
    musl_path=$3
    ;;
*) fail 'usage: run.sh [--probe|void|alpine|opensuse] <gnu-binary> <musl-binary>' ;;
esac
command -v docker >/dev/null 2>&1 || fail 'Docker is required'
docker info >/dev/null 2>&1 || fail 'Docker daemon is required'
command -v file >/dev/null 2>&1 || fail 'file is required for binary validation'

check_binary() {
    [ -f "$1" ] && [ -r "$1" ] && [ -x "$1" ] || fail "missing readable executable binary: $1"
    description=$(file -Lb "$1")
    case "$description" in
    *ELF*64-bit*x86-64*) ;;
    *) fail "not an x86_64 ELF: $1 ($description)" ;;
    esac
    case "$2:$description" in
    gnu:*interpreter*ld-linux-x86-64.so.2* | musl:*static-pie\ linked* | musl:*statically\ linked* | musl:*interpreter*ld-musl-x86_64.so.1*) ;;
    *) fail "not an x86_64 $2 binary: $1 ($description)" ;;
    esac
}

check_binary "$gnu_path" gnu
check_binary "$musl_path" musl
gnu=$(realpath "$gnu_path")
musl=$(realpath "$musl_path")

probe() {
    distro=$1
    image=$2
    binary=$3
    case_name=${4:-probe}
    # Only the binary crosses the container boundary; the script is stdin.
    docker run --rm -i --mount "type=bind,src=$binary,dst=/opt/oxiclean,readonly" --entrypoint /bin/sh "$image" -s -- "$distro" 'OXICLEAN_DISTRO_SMOKE_018' "$case_name" <tests/distro-smoke/scenario.sh
}

if [ "$mode" = --probe ]; then
    probe void "$VOID_IMAGE" "$gnu"
    probe alpine "$ALPINE_IMAGE" "$musl"
    probe opensuse "$OPENSUSE_IMAGE" "$gnu"
elif [ "$mode" = void ]; then
    probe void "$VOID_IMAGE" "$gnu" normal
    probe void "$VOID_IMAGE" "$gnu" deep
elif [ "$mode" = alpine ]; then
    probe alpine "$ALPINE_IMAGE" "$musl" normal
    probe alpine "$ALPINE_IMAGE" "$musl" deep
elif [ "$mode" = opensuse ]; then
    probe opensuse "$OPENSUSE_IMAGE" "$gnu" normal
else
    probe void "$VOID_IMAGE" "$gnu" normal
    probe void "$VOID_IMAGE" "$gnu" deep
    probe alpine "$ALPINE_IMAGE" "$musl" normal
    probe alpine "$ALPINE_IMAGE" "$musl" deep
    probe opensuse "$OPENSUSE_IMAGE" "$gnu" normal
fi
