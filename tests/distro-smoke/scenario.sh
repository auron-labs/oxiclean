#!/bin/sh
set -eu

fail() {
    echo "distro-smoke guard: $*" >&2
    exit 1
}

[ "$#" -ge 2 ] && [ "$#" -le 3 ] && [ "$2" = OXICLEAN_DISTRO_SMOKE_018 ] || fail 'missing sentinel'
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
[ "$#" -eq 3 ] || exit 0
[ "$3" = probe ] && exit 0

[ "$1" = void ] || fail 'scenario only implemented for Void'
case "$3" in
normal | deep) ;;
*) fail 'unknown scenario' ;;
esac
case_name=$3

cache=/var/cache/xbps
xbps-install -Syu -y || fail 'xbps update failed'
xbps-remove -O -y || fail 'xbps pre-clean failed'
xbps-install -S -y curl || fail 'curl install failed'
pkgver=$(xbps-query -p pkgver curl) || fail 'curl not installed'
[ -n "$pkgver" ] || fail 'empty curl pkgver'
set -- "$cache/$pkgver".*.xbps
[ "$#" -eq 1 ] && [ -f "$1" ] && [ -s "$1" ] || fail 'exact curl archive missing or ambiguous'
archive=$1
if [ "$case_name" = deep ]; then
    xbps-remove -y curl || fail 'curl removal failed'
    if xbps-query -p pkgver curl >/dev/null 2>&1; then
        fail 'curl still installed'
    fi
    [ -s "$archive" ] || fail 'curl archive missing after removal'
else
    checksum=$(sha256sum "$archive") || fail 'cannot checksum curl archive'
fi
before=$(du -sk "$cache") || fail 'cannot measure cache'
before=${before%%[!0-9]*}
[ "$before" -gt 0 ] || fail 'empty cache'

if [ "$case_name" = deep ]; then
    output=$(/opt/oxiclean --packages --yes --deep) || fail 'oxiclean package cleanup failed'
else
    output=$(/opt/oxiclean --packages --yes) || fail 'oxiclean package cleanup failed'
fi
printf '%s\n' "$output"
printf '%s\n' "$output" | grep -Fq 'Void Linux (xbps)' || fail 'wrong distro or package manager'
printf '%s\n' "$output" | grep -Fq 'xbps cache cleaned' || fail 'xbps cleanup not reported'
after=$(du -sk "$cache") || fail 'cannot measure cache after cleanup'
after=${after%%[!0-9]*}

if [ "$case_name" = normal ]; then
    installed=$(xbps-query -p pkgver curl) || fail 'curl no longer installed'
    [ "$installed" = "$pkgver" ] || fail 'curl version changed'
    [ -s "$archive" ] || fail 'current curl archive removed'
    current_checksum=$(sha256sum "$archive") || fail 'cannot checksum curl archive after cleanup'
    [ "$current_checksum" = "$checksum" ] || fail 'current curl archive changed'
    [ "$after" -eq "$before" ] || fail 'normal cleanup changed cache KiB'
    printf '%s\n' "$output" | grep -Fq 'Cached current versions kept' || fail 'normal keep message missing'
else
    [ ! -e "$archive" ] || fail 'uninstalled curl archive retained'
    [ "$after" -lt "$before" ] || fail 'deep cleanup did not reduce cache KiB'
    printf '%s\n' "$output" | grep -Fq 'Package cache freed:' || fail 'reduction not reported'
fi
echo "VOID_CACHE_OK:$case_name:$pkgver:$before:$after"
