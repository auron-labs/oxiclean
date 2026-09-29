#!/bin/sh
# shellcheck disable=SC1090,SC2034,SC2329 # Installer is sourced dynamically and calls test overrides.
set -eu

root=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
installer="$root/install.sh"

fail() {
    printf 'FAIL: %s\n' "$1" >&2
    exit 1
}

assert_trusted_path() {
    case "$1" in
    /usr/local/sbin/* | /usr/local/bin/* | /usr/sbin/* | /usr/bin/* | /sbin/* | /bin/* | /nix/var/nix/profiles/default/bin/*) ;;
    *) fail "expected trusted path, got $1" ;;
    esac
}

source_output=$(OXICLEAN_INSTALLER_TEST=1 sh -c '. "$1"' sh "$installer")
[ -z "$source_output" ] || fail "test-mode source produced output"

OXICLEAN_INSTALLER_TEST=1
export OXICLEAN_INSTALLER_TEST
. "$installer"

expected_path='/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/nix/var/nix/profiles/default/bin'
[ "$TRUSTED_PATH" = "$expected_path" ] || fail "unexpected trusted command path"

install_path=$(resolve_trusted_command install) || fail "could not resolve install"
env_path=$(resolve_trusted_command env) || fail "could not resolve env"
assert_trusted_path "$install_path"

if resolve_trusted_command /usr/bin/install >/dev/null 2>&1; then
    fail "resolver accepted an absolute command name"
fi
if resolve_trusted_command bin/install >/dev/null 2>&1; then
    fail "resolver accepted a command name containing a slash"
fi

tmp=$(mktemp -d "${TMPDIR:-/tmp}/oxiclean-install-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
shadow="$tmp/install"
printf '#!/bin/sh\nexit 1\n' >"$shadow"
chmod +x "$shadow"

resolved=$(PATH="$tmp" resolve_trusted_command install) || fail "resolver used PATH shadow"
[ "$resolved" != "$shadow" ] || fail "resolver selected PATH shadow"
assert_trusted_path "$resolved"

for helper in sudo doas; do
    shadow="$tmp/$helper"
    printf '#!/bin/sh\nexit 1\n' >"$shadow"
    chmod +x "$shadow"
    resolved=$(PATH="$tmp" resolve_trusted_command "$helper" || true)
    [ "$resolved" != "$shadow" ] || fail "resolver selected $helper PATH shadow"
    [ -z "$resolved" ] || assert_trusted_path "$resolved"
done

user_nix="$tmp/.nix-profile/bin"
mkdir -p "$user_nix"
user_only="oxiclean-user-nix-shadow-$$"
printf '#!/bin/sh\nexit 1\n' >"$user_nix/$user_only"
chmod +x "$user_nix/$user_only"
if HOME="$tmp" PATH="$user_nix" resolve_trusted_command "$user_only" >/dev/null 2>&1; then
    fail "resolver trusted a user Nix profile"
fi

fake_install="$tmp/fake-install"
fake_sudo="$tmp/fake-sudo"
fake_doas="$tmp/fake-doas"
install_log="$tmp/install.log"
sudo_log="$tmp/sudo.log"
doas_log="$tmp/doas.log"
cat >"$fake_install" <<'EOF'
#!/bin/sh
printf '%s\n' "$PATH" >"$OXICLEAN_INSTALL_LOG"
EOF
cat >"$fake_sudo" <<'EOF'
#!/bin/sh
printf 'called\n' >"$OXICLEAN_SUDO_LOG"
exec "$@"
EOF
cat >"$fake_doas" <<'EOF'
#!/bin/sh
printf 'called\n' >"$OXICLEAN_DOAS_LOG"
exit 1
EOF
chmod +x "$fake_install" "$fake_sudo" "$fake_doas"

export OXICLEAN_INSTALL_LOG="$install_log" OXICLEAN_SUDO_LOG="$sudo_log" OXICLEAN_DOAS_LOG="$doas_log"
bin="$tmp/download"
: >"$bin"
install_cmd="$fake_install"
sudo_cmd="$fake_sudo"
doas_cmd="$fake_doas"
DEST="$tmp/writable"
mkdir "$DEST"
install_binary
[ -f "$install_log" ] || fail "writable install did not run install command"
[ ! -e "$sudo_log" ] || fail "writable install escalated privileges"
[ ! -e "$doas_log" ] || fail "writable install invoked doas"

rm -f "$install_log"
DEST="$tmp/not-writable"
install_binary >/dev/null 2>&1
[ -f "$sudo_log" ] || fail "privileged install did not prefer sudo"
[ ! -e "$doas_log" ] || fail "privileged install invoked doas despite sudo"
[ "$(cat "$install_log")" = "$TRUSTED_PATH" ] || fail "privileged child did not receive trusted PATH"

printf 'install.sh resolver tests passed\n'

# The installer is sourced only in test mode. All destinations are temporary;
# the fake downloaders are the only curl/wget commands reachable by these runs.
for pair in 'x86_64 x86_64' 'amd64 x86_64' 'aarch64 aarch64' 'arm64 aarch64'; do
    # shellcheck disable=SC2086 # Split the table row into architecture and expected asset architecture.
    set -- $pair
    [ "$(normalize_arch "$1")" = "$2" ] || fail "architecture mapping for $1"
done
if (normalize_arch unsupported) >"$tmp/output" 2>&1; then
    fail 'unsupported architecture accepted'
fi
for libc in gnu musl; do
    [ "$(OXICLEAN_LIBC="$libc" detect_libc)" = "$libc" ] || fail "libc override $libc"
done

stub_dir="$tmp/stubs"
mkdir "$stub_dir"
cat >"$stub_dir/uname" <<'EOF'
#!/bin/sh
case "$1" in
-s) printf 'Linux\n' ;;
-m) printf '%s\n' "$TEST_ARCH" ;;
*) exit 1 ;;
esac
EOF
cat >"$stub_dir/curl" <<'EOF'
#!/bin/sh
printf 'curl %s\n' "$2" >"$TEST_URL_LOG"
[ "$TEST_DOWNLOAD" != failure ] || exit 1
if [ "$TEST_DOWNLOAD" = empty ]; then : >"$4"; else cp "$TEST_PAYLOAD" "$4"; fi
EOF
cat >"$stub_dir/wget" <<'EOF'
#!/bin/sh
printf 'wget %s\n' "$3" >"$TEST_URL_LOG"
[ "$TEST_DOWNLOAD" != failure ] || exit 1
if [ "$TEST_DOWNLOAD" = empty ]; then : >"$2"; else cp "$TEST_PAYLOAD" "$2"; fi
EOF
chmod +x "$stub_dir"/*
PATH="$stub_dir:$PATH"
export PATH
TEST_URL_LOG="$tmp/url.log"
TEST_PAYLOAD="$install_path"
TEST_DOWNLOAD=success
TEST_ARCH=x86_64
OXICLEAN_LIBC=gnu
DEST="$tmp/destination"
mkdir "$DEST"
export TEST_URL_LOG TEST_PAYLOAD TEST_DOWNLOAD TEST_ARCH OXICLEAN_LIBC

# Main still resolves the real system install command, but only writes into DEST.
# Neither the fake fetch nor destination is an environment hook in install.sh.
run_installer() (
    need() {
        case "$1" in
        curl) [ "${TEST_CURL:-yes}" = yes ] ;;
        wget) [ "${TEST_WGET:-yes}" = yes ] ;;
        *) command -v "$1" >/dev/null 2>&1 ;;
        esac
    }
    resolve_trusted_command() {
        case "$1" in
        install) printf '%s\n' "$install_path" ;;
        env) printf '%s\n' "$env_path" ;;
        sudo | doas) return 1 ;;
        *) return 1 ;;
        esac
    }
    main
)

expect_failure() {
    rm -f "$TEST_URL_LOG" "$DEST/oxiclean"
    if run_installer >"$tmp/output" 2>&1; then
        fail "expected failure: $1"
    fi
    grep -F "$1" "$tmp/output" >/dev/null || fail "missing failure message: $1"
    [ ! -e "$DEST/oxiclean" ] || fail "installed after failure: $1"
}

for arch_pair in 'x86_64 x86_64' 'amd64 x86_64' 'aarch64 aarch64' 'arm64 aarch64'; do
    # shellcheck disable=SC2086 # Split the table row into architecture and expected asset architecture.
    set -- $arch_pair
    TEST_ARCH="$1"
    for libc in gnu musl; do
        OXICLEAN_LIBC="$libc"
        rm -f "$TEST_URL_LOG" "$DEST/oxiclean"
        run_installer >"$tmp/output" 2>&1 || fail "install failed for $1/$libc"
        [ "$(cat "$TEST_URL_LOG")" = "curl https://github.com/croaky-fx/oxiclean/releases/latest/download/oxiclean-$2-linux-$libc" ] || fail "wrong URL for $1/$libc"
        [ -x "$DEST/oxiclean" ] || fail "missing installed executable for $1/$libc"
    done
done

TEST_CURL=no
export TEST_CURL
rm -f "$TEST_URL_LOG" "$DEST/oxiclean"
run_installer >"$tmp/output" 2>&1 || fail 'wget fallback failed'
[ "$(cat "$TEST_URL_LOG")" = 'wget https://github.com/croaky-fx/oxiclean/releases/latest/download/oxiclean-aarch64-linux-musl' ] || fail 'wget URL mismatch'
TEST_WGET=no
export TEST_WGET
expect_failure 'need curl or wget'
[ ! -e "$TEST_URL_LOG" ] || fail 'missing downloader contacted a client'
unset TEST_CURL TEST_WGET

TEST_DOWNLOAD=failure
export TEST_DOWNLOAD
expect_failure 'download failed'
[ -f "$TEST_URL_LOG" ] || fail 'failed download did not attempt fetch'
TEST_DOWNLOAD=empty
export TEST_DOWNLOAD
expect_failure 'downloaded file is empty'
TEST_DOWNLOAD=success
printf 'not ELF\n' >"$tmp/not-elf"
TEST_PAYLOAD="$tmp/not-elf"
export TEST_DOWNLOAD TEST_PAYLOAD
expect_failure 'not a valid Linux binary'

printf '\177ELFbroken\n' >"$tmp/broken-elf"
TEST_PAYLOAD="$tmp/broken-elf"
export TEST_PAYLOAD
expect_failure 'downloaded binary did not run'
TEST_PAYLOAD="$install_path"
export TEST_PAYLOAD

DEST="$tmp/no-such-directory"
expect_failure 'no sudo or doas found'
DEST="$tmp/destination"

OXICLEAN_LIBC=invalid
export OXICLEAN_LIBC
expect_failure 'invalid OXICLEAN_LIBC'
[ ! -e "$TEST_URL_LOG" ] || fail 'invalid libc contacted downloader'

# Normal execution and sourcing ignore test-only destination/fetch environment
# variables. Invalid libc stops both paths before any download or install.
OXICLEAN_DEST="$DEST" OXICLEAN_FETCH="$stub_dir/curl" OXICLEAN_INSTALLER_TEST=0 sh "$installer" >"$tmp/output" 2>&1 && fail 'executed installer accepted invalid libc'
grep -F 'invalid OXICLEAN_LIBC' "$tmp/output" >/dev/null || fail 'normal execution did not run main'
OXICLEAN_DEST="$DEST" OXICLEAN_FETCH="$stub_dir/curl" OXICLEAN_INSTALLER_TEST=0 sh -c '. "$1"' sh "$installer" >"$tmp/output" 2>&1 && fail 'normal source accepted invalid libc'
grep -F 'invalid OXICLEAN_LIBC' "$tmp/output" >/dev/null || fail 'normal source did not run main'
[ ! -e "$TEST_URL_LOG" ] || fail 'normal installer contacted downloader'

printf 'install.sh mapping and control-flow tests passed\n'
