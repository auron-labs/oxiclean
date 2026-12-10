#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
workflow=${1:-.github/workflows/ci.yml}

awk '
    /^      - / {
        toolchain_job = ""
        in_toolchain_with = 0
    }
    /^      - uses: / {
        uses++
        action = $3
        sub(/^.*@/, "", action)
        if (length(action) == 40 && action !~ /[^0-9a-f]/) pinned_uses++
    }
    /^  [a-zA-Z0-9_-]+:$/ {
        job = $1
        sub(/:$/, "", job)
        if (job == "msrv") msrv_jobs++
        if (job == "test") stable_jobs++
    }
    /^        [a-zA-Z0-9_-]+:/ {
        in_toolchain_with = toolchain_job != "" && $0 ~ /^        with:[[:space:]]*$/
    }
    job == "msrv" {
        if ($0 ~ /^      - uses: dtolnay\/rust-toolchain@/) {
            msrv_toolchains++
            toolchain_job = "msrv"
        }
        if (toolchain_job == "msrv" && in_toolchain_with && $0 ~ /^          toolchain: [^[:space:]]+[[:space:]]*$/) {
            msrv_inputs++
            if ($0 ~ /^          toolchain: '\''1\.91'\''[[:space:]]*$/) msrv_exact++
        }
        if ($0 ~ /^      - run: cargo check([[:space:]]|$)/) {
            msrv_checks++
            if ($0 ~ /^      - run: cargo check --locked[[:space:]]*$/) msrv_locked++
        }
    }
    job == "test" {
        if ($0 ~ /^      - uses: dtolnay\/rust-toolchain@/) {
            stable_toolchains++
            toolchain_job = "test"
        }
        if (toolchain_job == "test" && in_toolchain_with && $0 ~ /^          toolchain: stable[[:space:]]*$/) stable_inputs++
        if (toolchain_job == "test" && in_toolchain_with && $0 ~ /^          components: clippy, rustfmt[[:space:]]*$/) stable_components++
        if ($0 ~ /^      - run: cargo (build|test|clippy)([[:space:]]|$)/) {
            command = $4
            stable_commands[command]++
            if ($0 !~ /[[:space:]]--locked([[:space:]]|$)/) {
                print "unlocked stable command: " $0 > "/dev/stderr"
                failed = 1
            }
        }
        if ($0 ~ /^      - run: cargo fmt -- --check[[:space:]]*$/) stable_format++
    }
    END {
        if (uses != 5 || pinned_uses != uses) {
            print "all five CI actions must use full commit SHAs" > "/dev/stderr"
            failed = 1
        }
        if (msrv_jobs != 1 || msrv_toolchains != 1 || msrv_inputs != 1 || msrv_exact != 1 || msrv_checks != 1 || msrv_locked != 1) {
            print "MSRV job must explicitly select Rust 1.91 and run cargo check --locked" > "/dev/stderr"
            failed = 1
        }
        if (stable_jobs != 1 || stable_toolchains != 1 || stable_inputs != 1 || stable_components != 1 || stable_commands["build"] != 1 || stable_commands["test"] != 1 || stable_commands["clippy"] != 1 || stable_format != 1) {
            print "stable job must build, test, lint and format" > "/dev/stderr"
            failed = 1
        }
        exit failed
    }
' "$workflow"
