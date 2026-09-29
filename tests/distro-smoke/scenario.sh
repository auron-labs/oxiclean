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

case "$3" in
normal | deep) ;;
*) fail 'unknown scenario' ;;
esac
case_name=$3

if [ "$1" = alpine ]; then
    cache=/var/cache/apk
    apk update || fail 'apk update failed'
    apk info -e busybox >/dev/null || fail 'busybox not installed'
    pkgver=$(apk list --installed busybox | awk 'NR == 1 { print $1 } END { if (NR != 1) exit 1 }') || fail 'exact installed busybox version missing'
    case "$pkgver" in busybox-*) ;; *) fail 'invalid installed busybox version' ;; esac
    apk fetch --output "$cache" busybox || fail 'busybox fetch failed'
    archive=$cache/$pkgver.apk
    [ -f "$archive" ] && [ -s "$archive" ] || fail 'matching busybox archive missing or empty'
    checksum=$(sha256sum "$archive") || fail 'cannot checksum busybox archive'
    before=$(du -sk "$cache") || fail 'cannot measure cache'
    before=${before%%[!0-9]*}
    [ "$before" -gt 0 ] || fail 'empty cache'
    files_before=$(find "$cache" -type f | wc -l) || fail 'cannot count cache files'
    [ "$files_before" -gt 0 ] || fail 'no regular cache files'

    if [ "$case_name" = deep ]; then
        output=$(/opt/oxiclean --packages --yes --deep) || fail 'oxiclean package cleanup failed'
    else
        output=$(/opt/oxiclean --packages --yes) || fail 'oxiclean package cleanup failed'
    fi
    printf '%s\n' "$output"
    printf '%s\n' "$output" | grep -Fq 'Alpine Linux (apk)' || fail 'wrong distro or package manager'
    after=$(du -sk "$cache") || fail 'cannot measure cache after cleanup'
    after=${after%%[!0-9]*}
    files_after=$(find "$cache" -type f | wc -l) || fail 'cannot count cache files after cleanup'

    if [ "$case_name" = normal ]; then
        installed=$(apk list --installed busybox | awk 'NR == 1 { print $1 } END { if (NR != 1) exit 1 }') || fail 'busybox no longer installed'
        [ "$installed" = "$pkgver" ] || fail 'busybox version changed'
        [ -s "$archive" ] || fail 'installed busybox archive removed'
        current_checksum=$(sha256sum "$archive") || fail 'cannot checksum busybox archive after cleanup'
        [ "$current_checksum" = "$checksum" ] || fail 'installed busybox archive changed'
        [ "$after" -eq "$before" ] || fail 'normal cleanup changed cache KiB'
        [ "$files_after" -eq "$files_before" ] || fail 'normal cleanup changed regular cache file count'
        printf '%s\n' "$output" | grep -Fq 'apk cache cleaned' || fail 'apk cleanup not reported'
        printf '%s\n' "$output" | grep -Fq 'Cached current versions kept' || fail 'normal keep message missing'
    else
        [ ! -e "$archive" ] || fail 'deep cleanup retained busybox archive'
        [ "$files_after" -eq 0 ] || fail 'deep cleanup retained regular cache files'
        [ "$after" -lt "$before" ] || fail 'deep cleanup did not reduce cache KiB'
        printf '%s\n' "$output" | grep -Fq 'apk cache cleared' || fail 'deep cleanup not reported'
        printf '%s\n' "$output" | grep -Fq 'Package cache freed:' || fail 'reduction not reported'
    fi
    echo "ALPINE_CACHE_OK:$case_name:$pkgver:$before:$after:$files_before:$files_after"
    exit 0
fi

[ "$1" = void ] || fail 'scenario only implemented for Void and Alpine'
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
