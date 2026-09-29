#!/bin/sh
set -eu

cd "$(dirname "$0")/../.."
launcher=tests/distro-smoke/run.sh
scenario=tests/distro-smoke/scenario.sh
images=tests/distro-smoke/images.env
workflow=${DISTRO_SMOKE_WORKFLOW:-.github/workflows/distro-smoke.yml}
launcher=${DISTRO_SMOKE_LAUNCHER:-$launcher}
scenario=${DISTRO_SMOKE_SCENARIO:-$scenario}

fail() {
    echo "distro-smoke static check: $*" >&2
    exit 1
}

for name in VOID_IMAGE ALPINE_IMAGE OPENSUSE_IMAGE; do
    value=$(sed -n "s/^$name=//p" "$images")
    [ "$(printf '%s\n' "$value" | wc -l)" -eq 1 ] || fail "$name missing or duplicated"
    printf '%s\n' "$value" | grep -Eq '^[a-z0-9./_-]+@sha256:[a-f0-9]{64}$' || fail "$name is not pinned"
done

# The workflow is deliberately a small allowlist: no other triggers, steps,
# shell commands or artifact paths may be added without reviewing this guard.
header=$(sed -n '1,/^jobs:$/p' "$workflow")
expected_header=$(
    cat <<'EOF'
name: Distro smoke

on:
  workflow_dispatch:
  schedule:
    - cron: '17 3 * * 2'

permissions:
  contents: read

concurrency:
  group: distro-smoke-${{ github.ref }}
  cancel-in-progress: true

jobs:
EOF
)
[ "$header" = "$expected_header" ] || fail 'unexpected trigger, permissions or concurrency'
[ "$(grep -c '^  smoke:$' "$workflow")" -eq 1 ] || fail 'expected one smoke job'
[ "$(sed -n '/^jobs:$/,$p' "$workflow" | grep -Ec '^  [[:alnum:]_-]+:$')" -eq 1 ] || fail 'unexpected job'
grep -Fxq '    runs-on: ubuntu-latest' "$workflow" || fail 'runner missing'
grep -Fxq '    timeout-minutes: 30' "$workflow" || fail '30-minute timeout missing'
[ "$(grep -c 'timeout-minutes:' "$workflow")" -eq 1 ] || fail 'unexpected timeout'

expected_steps=$(
    cat <<'EOF'
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262 # v4
      - uses: dtolnay/rust-toolchain@02cb101ec7c40f2c49e1d9714d64511d8e1b74de # master v1
      - name: Install musl tools
        run: sudo apt-get install -y musl-tools
      - name: Build GNU
        run: cargo build --locked --release --target x86_64-unknown-linux-gnu
      - name: Build musl
        run: cargo build --locked --release --target x86_64-unknown-linux-musl
      - name: Check host-safety guards
        run: sh tests/distro-smoke/static_check.sh
      - name: Run guarded scenarios
        run: sh tests/distro-smoke/run.sh target/x86_64-unknown-linux-gnu/release/oxiclean target/x86_64-unknown-linux-musl/release/oxiclean 2>&1 | tee distro-smoke.log
      - uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4
EOF
)
steps=$(grep -E '^      - (uses:|name:)|^        run:' "$workflow")
[ "$steps" = "$expected_steps" ] || fail 'unexpected step or shell command (including target paths)'
toolchain_step=$(sed -n '/^      - uses: dtolnay\/rust-toolchain@/,/^      - name: Install musl tools$/p' "$workflow")
expected_toolchain_step=$(
    cat <<'EOF'
      - uses: dtolnay/rust-toolchain@02cb101ec7c40f2c49e1d9714d64511d8e1b74de # master v1
        with:
          toolchain: stable
          targets: x86_64-unknown-linux-gnu,x86_64-unknown-linux-musl
      - name: Install musl tools
EOF
)
[ "$toolchain_step" = "$expected_toolchain_step" ] || fail 'master-pinned action requires stable toolchain and both targets'
[ "$(grep -c '^[[:space:]]*toolchain:' "$workflow")" -eq 1 ] || fail 'unexpected toolchain input'
# An explicit bash shell makes GitHub Actions run this pipeline with -e -o
# pipefail; otherwise tee can hide a failing guarded launcher from failure().
scenario_step=$(sed -n '/^      - name: Run guarded scenarios$/,/^      - uses: actions\/upload-artifact@/p' "$workflow")
expected_scenario_step=$(
    cat <<'EOF'
      - name: Run guarded scenarios
        shell: bash
        run: sh tests/distro-smoke/run.sh target/x86_64-unknown-linux-gnu/release/oxiclean target/x86_64-unknown-linux-musl/release/oxiclean 2>&1 | tee distro-smoke.log
      - uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4
EOF
)
[ "$scenario_step" = "$expected_scenario_step" ] || fail 'launcher pipeline must run under bash with pipefail'
[ "$(grep -c '^[[:space:]]*shell:' "$workflow")" -eq 1 ] || fail 'unexpected shell override'
grep -Fxq '          persist-credentials: false' "$workflow" || fail 'checkout credentials must not persist'
upload=$(sed -n '/^      - uses: actions\/upload-artifact@/,$p' "$workflow")
expected_upload=$(
    cat <<'EOF'
      - uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02 # v4
        if: failure()
        with:
          name: distro-smoke-log
          path: distro-smoke.log
          if-no-files-found: ignore
EOF
)
[ "$upload" = "$expected_upload" ] || fail 'only logs may upload, and only on failure'
[ "$(grep -c '^[[:space:]]*if:' "$workflow")" -eq 1 ] || fail 'unexpected step condition'
[ "$(grep -c '^[[:space:]]*path:' "$workflow")" -eq 1 ] || fail 'unexpected artifact path'
[ "$(grep -c '^[[:space:]]*targets:' "$workflow")" -eq 1 ] || fail 'unexpected toolchain target'
[ "$(grep -c '^      - uses:' "$workflow")" -eq 3 ] || fail 'unexpected action count'
[ "$(grep -Ec '^[[:space:]]+(- )?run:' "$workflow")" -eq 5 ] || fail 'unexpected shell command count'

# Check all executable surfaces, not this checker itself. No host Docker
# privileges, namespaces, socket, writable system bind, or direct cleanup.
if grep -Ein -- '--privileged([=[:space:]]|$)|--(pid|ipc|uts|userns|cgroupns)[=[:space:]]host([[:space:]]|$)|--(net|network)[=[:space:]]host([[:space:]]|$)|--(device|cap-add|security-opt)([=[:space:]]|$)|/(var/)?run/docker\.sock|(-v|--volume|--mount).*(:|dst=|target=)/(etc|var|usr|bin|sbin|root|home|proc|sys|dev|run)(/|[:,[:space:]]|$)' "$workflow" "$launcher" "$scenario"; then
    fail 'unsafe container option or host mount'
fi
if grep -En '(^|[;&|[:space:]])(sudo[[:space:]]+)?(apt-get|apk|xbps-remove|zypper|dnf|yum|pacman)[[:space:]]+(clean|autoclean|cache|remove|-O|-Sc)|(^|[;&|[:space:]])(sudo[[:space:]]+)?(rm|find)[[:space:]]' "$launcher" "$workflow"; then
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
