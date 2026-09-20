#!/bin/sh
set -eu

root=$(CDPATH= cd "$(dirname "$0")/.." && pwd)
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
