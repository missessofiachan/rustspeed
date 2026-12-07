#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT_DIR"

DEST="${DEST:-$HOME/.local}"
action=build
install_enabled=1
run_gui=0

usage() {
    cat <<EOF
Usage: ./build-and-install.sh [OPTIONS]

With no arguments, choose an action from the interactive menu.

  --full          Build all available release artifacts and install them
  --test          Build debug artifacts and run workspace tests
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
    printf '  [q] Quit\n'
    read -r -p 'Choose [1]: ' choice
    case "${choice:-1}" in
        1) ;;
        2) install_enabled=0 ;;
        3) run_gui=1 ;;
        4) action=test ;;
        q|Q) exit 0 ;;
        *) printf 'Invalid choice: %s\n' "$choice" >&2; exit 2 ;;
    esac
else
    while (( $# > 0 )); do
        case "$1" in
            --full) action=build; shift ;;
            --test) action=test; shift ;;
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

if [[ "$action" == test ]]; then
    if (( run_gui == 1 || install_enabled == 0 )); then
        printf '%s\n' '--test cannot be combined with --run or --no-install' >&2
        exit 2
    fi
    printf '\n==> Building debug artifacts for integration tests\n'
    cargo build --workspace
    printf '\n==> Running workspace tests\n'
    cargo test --workspace
    exit 0
fi

manifest="$(mktemp "${TMPDIR:-/tmp}/rustspeed-artifacts.XXXXXXXX")"
trap 'rm -f -- "$manifest"' EXIT
start=$SECONDS
printf '\n==> Building release artifacts\n'
RUSTSPEED_ARTIFACT_MANIFEST="$manifest" ./scripts/build-all.sh
mapfile -t artifacts < "$manifest"
(( ${#artifacts[@]} >= 4 )) || { printf 'Build did not report required artifacts\n' >&2; exit 1; }

if (( install_enabled == 1 )); then
    for optional in librustspeed_preload_32.so rustspeed_wine.dll rustspeed_wine32.dll; do
        if [[ -e "$DEST/lib/$optional" ]] &&
            ! printf '%s\n' "${artifacts[@]}" | grep -Fxq "target/release/$optional"; then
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
rm -f -- "$manifest"
trap - EXIT
if (( run_gui == 1 )); then
    if (( install_enabled == 1 )); then
        exec "$DEST/bin/rustspeed-gui"
    else
        exec "$ROOT_DIR/target/release/rustspeed-gui"
    fi
fi
