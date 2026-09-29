#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
workflow=${1:-.github/workflows/ci.yml}

awk '
    /^  [a-zA-Z0-9_-]+:$/ {
        job = $1
        sub(/:$/, "", job)
        if (job == "msrv") msrv_jobs++
        if (job == "test") stable_jobs++
    }
    job == "msrv" {
        if ($0 ~ /^      - uses: dtolnay\/rust-toolchain@/) {
            msrv_toolchains++
            if ($0 ~ /^      - uses: dtolnay\/rust-toolchain@1\.85[[:space:]]*$/) msrv_exact++
        }
        if ($0 ~ /^      - run: cargo check([[:space:]]|$)/) {
            msrv_checks++
            if ($0 ~ /^      - run: cargo check --locked[[:space:]]*$/) msrv_locked++
        }
    }
    job == "test" {
        if ($0 ~ /^      - uses: dtolnay\/rust-toolchain@stable[[:space:]]*$/) stable_toolchains++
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
        if (msrv_jobs != 1 || msrv_toolchains != 1 || msrv_exact != 1 || msrv_checks != 1 || msrv_locked != 1) {
            print "MSRV job must use exactly Rust 1.85 and cargo check --locked" > "/dev/stderr"
            failed = 1
        }
        if (stable_jobs != 1 || stable_toolchains != 1 || stable_commands["build"] != 1 || stable_commands["test"] != 1 || stable_commands["clippy"] != 1 || stable_format != 1) {
            print "stable job must build, test, lint and format" > "/dev/stderr"
            failed = 1
        }
        exit failed
    }
' "$workflow"
