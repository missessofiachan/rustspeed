#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT_DIR"

DEST="${DEST:-$HOME/.local}"
action=build
profile=release
install_enabled=1
run_gui=0
timings=0
use_sccache=1
use_mold=0
instrumented=0
native=0
jobs="${CARGO_BUILD_JOBS:-}"

usage() {
    cat <<EOF
Usage: ./build-and-install.sh [OPTIONS]

With no arguments, choose an action from the interactive menu.

  --full          Build all available release artifacts and install them
  -q, --quick     Build a faster release-quick profile (without LTO)
  --test          Build debug artifacts and run workspace tests
  --timings       Generate Cargo HTML build timing reports
  -j, --jobs N    Limit concurrent Cargo jobs
  --instrumented  Keep debug information and frame pointers for profiling
  --native        Optimize for this CPU (not portable to other machines)
  --mold          Use mold for Linux links (not Windows DLLs)
  --no-sccache    Disable the compiler cache
  --no-install    Build without installing
  --run           Launch the GUI after building
  -d, --dest DIR  Install prefix (default: $HOME/.local)
  -h, --help      Show this help

Executables go in DIR/bin; preload libraries and Wine DLLs go in DIR/lib.
The release build uses scripts/build-all.sh, including its Distrobox cross-builds.
EOF
}

if (( $# == 0 )) && [[ -t 0 ]]; then
    printf '\nRustSpeed builder\n'
    printf '  [1] Build and install (default)\n'
    printf '  [2] Build only\n'
    printf '  [3] Build, install, and launch the GUI\n'
    printf '  [4] Run tests\n'
    printf '  [5] Quick build and install (no LTO)\n'
    printf '  [6] Build with Cargo timing reports\n'
    printf '  [7] Build with profiling information\n'
    printf '  [8] Build with mold\n'
    printf '  [q] Quit\n'
    read -r -p 'Choose [1]: ' choice
    case "${choice:-1}" in
        1) ;;
        2) install_enabled=0 ;;
        3) run_gui=1 ;;
        4) action=test ;;
        5) profile=release-quick ;;
        6) timings=1 ;;
        7) instrumented=1 ;;
        8) use_mold=1 ;;
        q|Q) exit 0 ;;
        *) printf 'Invalid choice: %s\n' "$choice" >&2; exit 2 ;;
    esac
else
    while (( $# > 0 )); do
        case "$1" in
            --full) action=build; profile=release; shift ;;
            -q|--quick) action=build; profile=release-quick; shift ;;
            --test) action=test; shift ;;
            --timings) timings=1; shift ;;
            -j|--jobs)
                (( $# >= 2 )) && [[ "$2" =~ ^[1-9][0-9]*$ ]] || { printf 'Invalid job count\n' >&2; exit 2; }
                jobs="$2"; shift 2 ;;
            --instrumented) instrumented=1; shift ;;
            --native) native=1; shift ;;
            --mold) use_mold=1; shift ;;
            --no-sccache) use_sccache=0; shift ;;
            --no-install) install_enabled=0; shift ;;
            --run) run_gui=1; shift ;;
            -d|--dest)
                (( $# >= 2 )) && [[ -n "$2" ]] || { printf 'Missing destination\n' >&2; exit 2; }
                DEST="$2"; shift 2 ;;
            -h|--help) usage; exit 0 ;;
            *) printf 'Unknown option: %s\n' "$1" >&2; usage >&2; exit 2 ;;
        esac
    done
fi

if [[ -n "$jobs" && ! "$jobs" =~ ^[1-9][0-9]*$ ]]; then
    printf 'Invalid job count: %s\n' "$jobs" >&2
    exit 2
fi
if [[ -n "$jobs" ]]; then export CARGO_BUILD_JOBS="$jobs"; fi
export RUSTSPEED_JOBS="$jobs" RUSTSPEED_PROFILE="$profile"
export RUSTSPEED_TIMINGS="$timings" RUSTSPEED_USE_SCCACHE="$use_sccache" RUSTSPEED_USE_MOLD="$use_mold"
if (( native == 1 )); then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C target-cpu=native"
fi
if (( instrumented == 1 )); then
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C force-frame-pointers=yes -C debuginfo=1 -C strip=none"
fi
if (( use_sccache == 0 )); then
    export RUSTC_WRAPPER="" CARGO_BUILD_RUSTC_WRAPPER=""
elif [[ "$action" == test && -z "${RUSTC_WRAPPER:-}" && -z "${CARGO_BUILD_RUSTC_WRAPPER:-}" ]]; then
    if command -v sccache >/dev/null 2>&1; then
        export RUSTC_WRAPPER
        RUSTC_WRAPPER="$(command -v sccache)"
    else
        printf 'Warning: sccache not found on host; building without it\n' >&2
    fi
fi

if [[ "$action" == test ]]; then
    if (( run_gui == 1 || install_enabled == 0 || timings == 1 || use_mold == 1 )); then
        printf '%s\n' '--test cannot be combined with --run, --no-install, --timings, or --mold' >&2
        exit 2
    fi
    printf '\n==> Building debug artifacts for integration tests\n'
    cargo build --workspace
    printf '\n==> Running workspace tests\n'
    cargo test --workspace
    exit 0
fi

manifest="$(mktemp "${TMPDIR:-/tmp}/rustspeed-artifacts.XXXXXXXX")"
start=$SECONDS
build_active=1
cleanup() {
    local rc=$?
    rm -f -- "$manifest"
    if (( rc != 0 && build_active == 1 && SECONDS - start >= 30 )) && command -v notify-send >/dev/null 2>&1; then
        notify-send -u critical "RustSpeed build failed" "$profile build failed (exit $rc)" || \
            printf 'Warning: desktop notification failed\n' >&2
    fi
}
trap cleanup EXIT
printf '\n==> Building %s artifacts (jobs: %s, sccache: %s, mold: %s)\n' \
    "$profile" "${jobs:-Cargo default}" "$use_sccache" "$use_mold"
RUSTSPEED_ARTIFACT_MANIFEST="$manifest" ./scripts/build-all.sh
mapfile -t artifacts < "$manifest"
(( ${#artifacts[@]} >= 4 )) || { printf 'Build did not report required artifacts\n' >&2; exit 1; }

if (( install_enabled == 1 )); then
    for optional in librustspeed_preload_32.so rustspeed_wine.dll rustspeed_wine32.dll; do
        if [[ -e "$DEST/lib/$optional" ]] &&
            ! printf '%s\n' "${artifacts[@]}" | grep -Fxq "target/$profile/$optional"; then
            printf 'Cannot update: %s exists but was not rebuilt. Restore its build dependencies or remove it manually.\n' "$DEST/lib/$optional" >&2
            exit 1
        fi
    done
    printf '\n==> Installing to %s\n' "$DEST"
    mkdir -p -- "$DEST/bin" "$DEST/lib"
    for artifact in "${artifacts[@]}"; do
        [[ -f "$artifact" ]] || { printf 'Missing build artifact: %s\n' "$artifact" >&2; exit 1; }
        name="${artifact##*/}"
        case "$name" in
            rustspeed-gui|rustspeed-cli|rustspeed-launch) dest="$DEST/bin/$name"; mode=755 ;;
            *) dest="$DEST/lib/$name"; mode=755 ;;
        esac
        install -m "$mode" -- "$artifact" "$dest"
        printf '  %s\n' "$dest"
    done
fi

printf '\n==> Done in %ds\n' "$((SECONDS - start))"
build_active=0
if (( timings == 1 )); then
    printf 'Cargo timing reports: target/cargo-timings/, target/soldier/cargo-timings/, and crates/rustspeed-wine-dll/target/cargo-timings/\n'
fi
if (( SECONDS - start >= 30 )) && command -v notify-send >/dev/null 2>&1; then
    notify-send "RustSpeed build complete" "$profile artifacts are ready" || \
        printf 'Warning: desktop notification failed\n' >&2
fi
rm -f -- "$manifest"
trap - EXIT
if (( run_gui == 1 )); then
    if (( install_enabled == 1 )); then
        exec "$DEST/bin/rustspeed-gui"
    else
        exec "$ROOT_DIR/target/$profile/rustspeed-gui"
    fi
fi
