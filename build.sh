#!/usr/bin/env bash
# Build nirc-rs. Needs a Rust toolchain (cargo) and a C compiler.
set -euo pipefail

usage() {
    cat <<EOF
Usage: $0 [mode] [--client ...]

Modes: release (default), debug, check, clippy, test, clean

Chat clients to build in. IRC is always included.
  --irc       IRC only, unless other clients are named too
  --matrix    Matrix, with end-to-end encryption (by far the largest)
  --discord   Discord
  --adc       ADC / DC++ hubs
  --stoat     Stoat
  --dcts      DCTS
  --all       all of them (default when none is named)

Examples:
  $0 --irc                  smallest and quickest build
  $0 --irc --matrix         IRC and Matrix
  $0 test --irc             run the tests of the IRC-only build
EOF
}

mode=release
clients=(irc)
chosen=0
all=0
for arg in "$@"; do
    case $arg in
        release|debug|check|clippy|test|clean) mode=$arg ;;
        --irc) chosen=1 ;;
        --matrix|--discord|--adc|--stoat|--dcts) chosen=1; clients+=("${arg#--}") ;;
        --all) all=1 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown argument: $arg" >&2; usage >&2; exit 1 ;;
    esac
done

features=()
if (( chosen && ! all )); then
    list=$(IFS=,; echo "${clients[*]}")
    features=(--no-default-features --features "$list")
    echo "nirc-rs: $mode, clients: $list"
else
    echo "nirc-rs: $mode, all clients"
fi

cd "$(dirname "$0")"
case $mode in
    release) cargo build --release "${features[@]}" ;;
    debug)   cargo build "${features[@]}" ;;
    check)   cargo check "${features[@]}" ;;
    clippy)  cargo clippy --all-targets "${features[@]}" -- -D warnings ;;
    test)    cargo test "${features[@]}" ;;
    clean)   cargo clean ;;
esac
