#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

profile="${RUSTSPEED_PROFILE:-release}"
case "$profile" in
    release|release-quick) ;;
    *) echo "Unsupported build profile: $profile" >&2; exit 2 ;;
esac
out="target/$profile"
build_options=(--profile "$profile")
if [[ "${RUSTSPEED_TIMINGS:-0}" == 1 ]]; then
    build_options+=(--timings)
fi

configure_sccache() {
    if [[ "${RUSTSPEED_USE_SCCACHE:-1}" == 0 ]]; then
        export RUSTC_WRAPPER="" CARGO_BUILD_RUSTC_WRAPPER=""
        echo "==> sccache disabled"
    elif [[ -n "${RUSTC_WRAPPER:-}" || -n "${CARGO_BUILD_RUSTC_WRAPPER:-}" ]]; then
        echo "==> Using configured Rust compiler wrapper"
    elif command -v sccache >/dev/null 2>&1; then
        export RUSTC_WRAPPER
        RUSTC_WRAPPER="$(command -v sccache)"
        echo "==> Using sccache: $RUSTC_WRAPPER"
    else
        echo "==> Warning: sccache not found; building without it" >&2
    fi
}

run_host_cargo() (
    configure_sccache
    if [[ "$1" == linux && "${RUSTSPEED_USE_MOLD:-0}" == 1 ]]; then
        shift
        command -v mold >/dev/null 2>&1 || { echo "mold not found on host" >&2; return 1; }
        local probe
        probe="$(printf 'int main(void){return 0;}' | mold -run cc -Wl,--version -x c - -o /dev/null 2>&1)" || {
            echo "mold linker probe failed: $probe" >&2; return 1;
        }
        grep -q '^mold ' <<<"$probe" || { echo "mold did not intercept the host linker" >&2; return 1; }
        export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$ROOT_DIR/scripts/mold-linker.sh"
        export CARGO_TARGET_I686_UNKNOWN_LINUX_GNU_LINKER="$ROOT_DIR/scripts/mold-linker.sh"
        cargo "$@"
    else
        shift
        cargo "$@"
    fi
)

run_box_cargo() {
    local box="$1" kind="$2"
    shift 2
    distrobox enter "$box" -- env \
        RUSTFLAGS="${RUSTFLAGS:-}" \
        RUSTSPEED_JOBS="${RUSTSPEED_JOBS:-}" \
        RUSTSPEED_USE_SCCACHE="${RUSTSPEED_USE_SCCACHE:-1}" \
        RUSTSPEED_USE_MOLD="${RUSTSPEED_USE_MOLD:-0}" \
        RUSTC_WRAPPER="${RUSTC_WRAPPER:-}" \
        CARGO_BUILD_RUSTC_WRAPPER="${CARGO_BUILD_RUSTC_WRAPPER:-}" \
        SCCACHE_DIR="${SCCACHE_DIR:-$HOME/.cache/sccache}" \
        SCCACHE_CACHE_SIZE="${SCCACHE_CACHE_SIZE:-10G}" \
        bash -c '
            set -e
            export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
            root="$1"; cd -- "$root"; kind="$2"; shift 2
            if [[ -n "$RUSTSPEED_JOBS" ]]; then export CARGO_BUILD_JOBS="$RUSTSPEED_JOBS"; fi
            if [[ "$RUSTSPEED_USE_SCCACHE" == 0 ]]; then
                export RUSTC_WRAPPER="" CARGO_BUILD_RUSTC_WRAPPER=""
                echo "==> sccache disabled"
            elif [[ -n "$RUSTC_WRAPPER" || -n "$CARGO_BUILD_RUSTC_WRAPPER" ]]; then
                echo "==> Using configured Rust compiler wrapper"
            elif command -v sccache >/dev/null 2>&1; then
                export RUSTC_WRAPPER
                RUSTC_WRAPPER="$(command -v sccache)"
                echo "==> Using sccache: $RUSTC_WRAPPER"
            else
                echo "==> Warning: sccache not found; building without it" >&2
            fi
            if [[ "$kind" == linux && "$RUSTSPEED_USE_MOLD" == 1 ]]; then
                command -v mold >/dev/null 2>&1 || { echo "mold not found in container" >&2; exit 1; }
                probe="$(printf "int main(void){return 0;}" | mold -run cc -Wl,--version -x c - -o /dev/null 2>&1)" || {
                    echo "mold linker probe failed: $probe" >&2; exit 1;
                }
                grep -q "^mold " <<<"$probe" || { echo "mold did not intercept the container linker" >&2; exit 1; }
                export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$root/scripts/mold-linker.sh"
                export CARGO_TARGET_I686_UNKNOWN_LINUX_GNU_LINKER="$root/scripts/mold-linker.sh"
            fi
            exec cargo "$@"
        ' _ "$ROOT_DIR" "$kind" "$@"
}

artifacts=(
    "$out/rustspeed-gui"
    "$out/rustspeed-cli"
    "$out/rustspeed-launch"
    "$out/librustspeed_preload.so"
)

echo "==> Building 64-bit Linux workspace (rustspeed-core, rustspeed-preload, rustspeed-cli, rustspeed-gui)..."
run_host_cargo linux build --workspace "${build_options[@]}"

can_link_32bit_host() {
    command -v gcc >/dev/null 2>&1 && \
        echo 'int main(void){return 0;}' | gcc -m32 -x c - -o /dev/null >/dev/null 2>&1
}

find_soldier_container() {
    if ! command -v distrobox >/dev/null 2>&1; then
        return 1
    fi
    local names
    names="$(distrobox list --no-color 2>/dev/null | awk -F'|' 'NR>1 {gsub(/^[ \t]+|[ \t]+$/, "", $2); if ($2 != "") print $2}')"
    if echo "$names" | grep -qx "rustspeed-soldier"; then
        echo "rustspeed-soldier"
        return 0
    fi
    return 1
}

find_distrobox_container() {
    if ! command -v distrobox >/dev/null 2>&1; then
        return 1
    fi
    local names
    names="$(distrobox list --no-color 2>/dev/null | awk -F'|' 'NR>1 {gsub(/^[ \t]+|[ \t]+$/, "", $2); if ($2 != "") print $2}')"
    if echo "$names" | grep -qx "fedora"; then
        echo "fedora"
        return 0
    fi
    local first
    first="$(echo "$names" | head -n 1)"
    if [[ -n "$first" ]]; then
        echo "$first"
        return 0
    fi
    return 1
}

# If the Debian 11 (glibc 2.31) Soldier compatibility container exists, relink
# librustspeed_preload.so inside it so Proton 5/6/7 (Soldier) and Proton 8+ (Sniper) both work.
if SOLDIER_BOX="$(find_soldier_container)"; then
    echo "==> Building 64-bit Soldier-compatible preload library (glibc 2.31) via distrobox ($SOLDIER_BOX)..."
    run_box_cargo "$SOLDIER_BOX" linux build -p rustspeed-preload "${build_options[@]}" --target-dir target/soldier
    cp "target/soldier/$profile/librustspeed_preload.so" "$out/librustspeed_preload.so"
fi

echo "==> Built 64-bit artifacts in $out/:"
ls -lh "$out/librustspeed_preload.so" "$out/rustspeed-launch" "$out/rustspeed-cli" "$out/rustspeed-gui"

# Build 32-bit (i686) preload library for 32-bit Proton/Wine & native Linux games
if rustup target list --installed 2>/dev/null | grep -q "i686-unknown-linux-gnu"; then
    if SOLDIER_BOX="$(find_soldier_container)"; then
        echo "==> Building 32-bit Soldier-compatible preload library (glibc 2.31) via distrobox ($SOLDIER_BOX)..."
        run_box_cargo "$SOLDIER_BOX" linux build -p rustspeed-preload --target i686-unknown-linux-gnu "${build_options[@]}" --target-dir target/soldier
        cp "target/soldier/i686-unknown-linux-gnu/$profile/librustspeed_preload.so" "$out/librustspeed_preload_32.so"
        artifacts+=("$out/librustspeed_preload_32.so")
        echo "==> Copied $out/librustspeed_preload_32.so"
    elif can_link_32bit_host; then
        echo "==> Building 32-bit Linux preload library on host (librustspeed_preload_32.so)..."
        run_host_cargo linux build -p rustspeed-preload --target i686-unknown-linux-gnu "${build_options[@]}"
        cp "target/i686-unknown-linux-gnu/$profile/librustspeed_preload.so" "$out/librustspeed_preload_32.so"
        artifacts+=("$out/librustspeed_preload_32.so")
        echo "==> Copied $out/librustspeed_preload_32.so"
    elif BOX_NAME="$(find_distrobox_container)"; then
        echo "==> Host lacks 32-bit multilib; building librustspeed_preload_32.so via distrobox ($BOX_NAME)..."
        run_box_cargo "$BOX_NAME" linux build -p rustspeed-preload --target i686-unknown-linux-gnu "${build_options[@]}"
        cp "target/i686-unknown-linux-gnu/$profile/librustspeed_preload.so" "$out/librustspeed_preload_32.so"
        artifacts+=("$out/librustspeed_preload_32.so")
        echo "==> Copied $out/librustspeed_preload_32.so"
    else
        echo "==> Warning: i686-unknown-linux-gnu is installed, but 32-bit glibc-devel (crt1.o) is missing on host and no distrobox container was found."
    fi
else
    echo "==> Skipping 32-bit preload lib (run 'rustup target add i686-unknown-linux-gnu' + install glibc-devel.i686 to support 32-bit games)"
fi

# Optionally cross-compile 64-bit Windows PE Wine hook DLL (rustspeed_wine.dll)
if rustup target list --installed 2>/dev/null | grep -q "x86_64-pc-windows-gnu"; then
    if command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
        echo "==> Cross-compiling 64-bit Windows PE Wine hook DLL on host (rustspeed_wine.dll)..."
        run_host_cargo windows build --manifest-path crates/rustspeed-wine-dll/Cargo.toml \
            --target x86_64-pc-windows-gnu "${build_options[@]}"
        cp "crates/rustspeed-wine-dll/target/x86_64-pc-windows-gnu/$profile/rustspeed_wine.dll" "$out/rustspeed_wine.dll"
        artifacts+=("$out/rustspeed_wine.dll")
        echo "==> Copied $out/rustspeed_wine.dll"
    elif BOX_NAME="$(find_distrobox_container)" && \
         distrobox enter "$BOX_NAME" -- bash -c "command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1"; then
        echo "==> Cross-compiling 64-bit Windows PE Wine hook DLL via distrobox ($BOX_NAME)..."
        run_box_cargo "$BOX_NAME" windows build --manifest-path crates/rustspeed-wine-dll/Cargo.toml \
            --target x86_64-pc-windows-gnu "${build_options[@]}"
        cp "crates/rustspeed-wine-dll/target/x86_64-pc-windows-gnu/$profile/rustspeed_wine.dll" "$out/rustspeed_wine.dll"
        artifacts+=("$out/rustspeed_wine.dll")
        echo "==> Copied $out/rustspeed_wine.dll"
    fi
fi

# Optionally cross-compile 32-bit Windows PE Wine hook DLL (rustspeed_wine32.dll)
if rustup target list --installed 2>/dev/null | grep -q "i686-pc-windows-gnu"; then
    if command -v i686-w64-mingw32-gcc >/dev/null 2>&1; then
        echo "==> Cross-compiling 32-bit Windows PE Wine hook DLL on host (rustspeed_wine32.dll)..."
        run_host_cargo windows build --manifest-path crates/rustspeed-wine-dll/Cargo.toml \
            --target i686-pc-windows-gnu "${build_options[@]}"
        cp "crates/rustspeed-wine-dll/target/i686-pc-windows-gnu/$profile/rustspeed_wine.dll" "$out/rustspeed_wine32.dll"
        artifacts+=("$out/rustspeed_wine32.dll")
        echo "==> Copied $out/rustspeed_wine32.dll"
    elif BOX_NAME="$(find_distrobox_container)" && \
         distrobox enter "$BOX_NAME" -- bash -c "command -v i686-w64-mingw32-gcc >/dev/null 2>&1"; then
        echo "==> Cross-compiling 32-bit Windows PE Wine hook DLL via distrobox ($BOX_NAME)..."
        run_box_cargo "$BOX_NAME" windows build --manifest-path crates/rustspeed-wine-dll/Cargo.toml \
            --target i686-pc-windows-gnu "${build_options[@]}"
        cp "crates/rustspeed-wine-dll/target/i686-pc-windows-gnu/$profile/rustspeed_wine.dll" "$out/rustspeed_wine32.dll"
        artifacts+=("$out/rustspeed_wine32.dll")
        echo "==> Copied $out/rustspeed_wine32.dll"
    fi
fi

if [[ -n "${RUSTSPEED_ARTIFACT_MANIFEST:-}" ]]; then
    printf '%s\n' "${artifacts[@]}" > "$RUSTSPEED_ARTIFACT_MANIFEST"
fi

echo ""
echo "Done! To use with Steam Proton or Linux native games, set Steam Launch Options to:"
echo "  $ROOT_DIR/$out/rustspeed-launch %command%"
echo ""
echo "And launch the control GUI with:"
echo "  $ROOT_DIR/$out/rustspeed-gui"
