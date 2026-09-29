#!/bin/sh
set -eu

fail() {
    echo "distro-smoke guard: $*" >&2
    exit 1
}

[ "$#" -eq 2 ] && [ "$2" = OXICLEAN_DISTRO_SMOKE_018 ] || fail 'missing sentinel'
[ -f /.dockerenv ] || fail 'not inside Docker'
[ "$(id -u)" -eq 0 ] || fail 'root required inside container'
[ -x /opt/oxiclean ] || fail 'binary missing inside container'
[ -r /etc/os-release ] || fail 'os-release missing'
# shellcheck source=/dev/null
. /etc/os-release
case "$1:$ID" in
void:void | alpine:alpine | opensuse:opensuse-tumbleweed) ;;
*) fail "unexpected distro identity: $1:$ID" ;;
esac

/opt/oxiclean --version >/dev/null || fail 'binary cannot run in this image'
echo "GUARD_PROBE_OK:$1"
# Future scenario tickets insert package setup/cleanup after this probe-only exit.
exit 0
