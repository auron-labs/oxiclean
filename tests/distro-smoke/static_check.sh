#!/bin/sh
set -eu

cd "$(dirname "$0")/../.."
launcher=tests/distro-smoke/run.sh
scenario=tests/distro-smoke/scenario.sh
images=tests/distro-smoke/images.env

fail() {
    echo "distro-smoke static check: $*" >&2
    exit 1
}

for name in VOID_IMAGE ALPINE_IMAGE OPENSUSE_IMAGE; do
    value=$(sed -n "s/^$name=//p" "$images")
    [ "$(printf '%s\n' "$value" | wc -l)" -eq 1 ] || fail "$name missing or duplicated"
    printf '%s\n' "$value" | grep -Eq '^[a-z0-9./_-]+@sha256:[a-f0-9]{64}$' || fail "$name is not pinned"
done

# Check the launcher and the in-container script, not this checker itself.
if grep -Ein -- '--privileged|--pid[= ]host|--network[= ]host|/var/run/docker\.sock|/run/docker\.sock|(-v|--volume|--mount).*(:|dst=|target=)/(etc|var)(/|[:, ]|$)' "$launcher" "$scenario"; then
    fail 'unsafe container option or host mount'
fi
if grep -En '(^|[;&|[:space:]])(sudo[[:space:]]+)?(apt-get|apk|xbps-remove|zypper|dnf|yum|pacman)[[:space:]]+(clean|cache|remove|-O|-Sc)' "$launcher"; then
    fail 'host package cleanup in launcher'
fi
grep -Fq 'docker run --rm' "$launcher" || fail 'docker run must remove fresh containers'
grep -Fq "type=bind,src=\$binary,dst=/opt/oxiclean,readonly" "$launcher" || fail 'binary must be the only read-only mount'
[ "$(grep -c 'docker run ' "$launcher")" -eq 1 ] || fail 'expected exactly one docker invocation'
[ "$(grep -o -- '--mount ' "$launcher" | wc -l)" -eq 1 ] || fail 'expected exactly one mount'
if grep 'docker run ' "$launcher" | grep -Eq -- '(^|[[:space:]])(-v|--volume)([=[:space:]]|$)'; then
    fail 'unexpected volume mount'
fi
grep -Fq '<tests/distro-smoke/scenario.sh' "$launcher" || fail 'scenario must be fed on stdin'
grep -Fq 'GUARD_PROBE_OK:' "$scenario" || fail 'guard probe token missing'
echo 'distro-smoke static check passed'
