#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

artifacts=(
    target/release/rustspeed-gui
    target/release/rustspeed-cli
    target/release/rustspeed-launch
    target/release/librustspeed_preload.so
)

echo "==> Building 64-bit Linux workspace (rustspeed-core, rustspeed-preload, rustspeed-cli, rustspeed-gui)..."
cargo build --workspace --release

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
    distrobox enter "$SOLDIER_BOX" -- bash -c \
        'export PATH="$HOME/.cargo/bin:$PATH"; cd -- "$1" && cargo build -p rustspeed-preload --release --target-dir target/soldier' _ "$ROOT_DIR"
    cp target/soldier/release/librustspeed_preload.so target/release/librustspeed_preload.so
fi

echo "==> Built 64-bit artifacts in target/release/:"
ls -lh target/release/librustspeed_preload.so \
       target/release/rustspeed-launch \
       target/release/rustspeed-cli \
       target/release/rustspeed-gui

# Build 32-bit (i686) preload library for 32-bit Proton/Wine & native Linux games
if rustup target list --installed 2>/dev/null | grep -q "i686-unknown-linux-gnu"; then
    if SOLDIER_BOX="$(find_soldier_container)"; then
        echo "==> Building 32-bit Soldier-compatible preload library (glibc 2.31) via distrobox ($SOLDIER_BOX)..."
        distrobox enter "$SOLDIER_BOX" -- bash -c \
            'export PATH="$HOME/.cargo/bin:$PATH"; cd -- "$1" && cargo build -p rustspeed-preload --target i686-unknown-linux-gnu --release --target-dir target/soldier' _ "$ROOT_DIR"
        cp target/soldier/i686-unknown-linux-gnu/release/librustspeed_preload.so \
           target/release/librustspeed_preload_32.so
        artifacts+=(target/release/librustspeed_preload_32.so)
        echo "==> Copied target/release/librustspeed_preload_32.so"
    elif can_link_32bit_host; then
        echo "==> Building 32-bit Linux preload library on host (librustspeed_preload_32.so)..."
        cargo build -p rustspeed-preload --target i686-unknown-linux-gnu --release
        cp target/i686-unknown-linux-gnu/release/librustspeed_preload.so \
           target/release/librustspeed_preload_32.so
        artifacts+=(target/release/librustspeed_preload_32.so)
        echo "==> Copied target/release/librustspeed_preload_32.so"
    elif BOX_NAME="$(find_distrobox_container)"; then
        echo "==> Host lacks 32-bit multilib; building librustspeed_preload_32.so via distrobox ($BOX_NAME)..."
        distrobox enter "$BOX_NAME" -- bash -lc \
            'cd -- "$1" && cargo build -p rustspeed-preload --target i686-unknown-linux-gnu --release' _ "$ROOT_DIR"
        cp target/i686-unknown-linux-gnu/release/librustspeed_preload.so \
           target/release/librustspeed_preload_32.so
        artifacts+=(target/release/librustspeed_preload_32.so)
        echo "==> Copied target/release/librustspeed_preload_32.so"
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
        cargo build --manifest-path crates/rustspeed-wine-dll/Cargo.toml \
            --target x86_64-pc-windows-gnu --release
        cp crates/rustspeed-wine-dll/target/x86_64-pc-windows-gnu/release/rustspeed_wine.dll \
           target/release/rustspeed_wine.dll
        artifacts+=(target/release/rustspeed_wine.dll)
        echo "==> Copied target/release/rustspeed_wine.dll"
    elif BOX_NAME="$(find_distrobox_container)" && \
         distrobox enter "$BOX_NAME" -- bash -c "command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1"; then
        echo "==> Cross-compiling 64-bit Windows PE Wine hook DLL via distrobox ($BOX_NAME)..."
        distrobox enter "$BOX_NAME" -- bash -c \
            'export PATH="$HOME/.cargo/bin:$PATH"; cd -- "$1" && cargo build --manifest-path crates/rustspeed-wine-dll/Cargo.toml --target x86_64-pc-windows-gnu --release' _ "$ROOT_DIR"
        cp crates/rustspeed-wine-dll/target/x86_64-pc-windows-gnu/release/rustspeed_wine.dll \
           target/release/rustspeed_wine.dll
        artifacts+=(target/release/rustspeed_wine.dll)
        echo "==> Copied target/release/rustspeed_wine.dll"
    fi
fi

# Optionally cross-compile 32-bit Windows PE Wine hook DLL (rustspeed_wine32.dll)
if rustup target list --installed 2>/dev/null | grep -q "i686-pc-windows-gnu"; then
    if command -v i686-w64-mingw32-gcc >/dev/null 2>&1; then
        echo "==> Cross-compiling 32-bit Windows PE Wine hook DLL on host (rustspeed_wine32.dll)..."
        cargo build --manifest-path crates/rustspeed-wine-dll/Cargo.toml \
            --target i686-pc-windows-gnu --release
        cp crates/rustspeed-wine-dll/target/i686-pc-windows-gnu/release/rustspeed_wine.dll \
           target/release/rustspeed_wine32.dll
        artifacts+=(target/release/rustspeed_wine32.dll)
        echo "==> Copied target/release/rustspeed_wine32.dll"
    elif BOX_NAME="$(find_distrobox_container)" && \
         distrobox enter "$BOX_NAME" -- bash -c "command -v i686-w64-mingw32-gcc >/dev/null 2>&1"; then
        echo "==> Cross-compiling 32-bit Windows PE Wine hook DLL via distrobox ($BOX_NAME)..."
        distrobox enter "$BOX_NAME" -- bash -c \
            'export PATH="$HOME/.cargo/bin:$PATH"; cd -- "$1" && cargo build --manifest-path crates/rustspeed-wine-dll/Cargo.toml --target i686-pc-windows-gnu --release' _ "$ROOT_DIR"
        cp crates/rustspeed-wine-dll/target/i686-pc-windows-gnu/release/rustspeed_wine.dll \
           target/release/rustspeed_wine32.dll
        artifacts+=(target/release/rustspeed_wine32.dll)
        echo "==> Copied target/release/rustspeed_wine32.dll"
    fi
fi

if [[ -n "${RUSTSPEED_ARTIFACT_MANIFEST:-}" ]]; then
    printf '%s\n' "${artifacts[@]}" > "$RUSTSPEED_ARTIFACT_MANIFEST"
fi

echo ""
echo "Done! To use with Steam Proton or Linux native games, set Steam Launch Options to:"
echo "  $ROOT_DIR/target/release/rustspeed-launch %command%"
echo ""
echo "And launch the control GUI with:"
echo "  $ROOT_DIR/target/release/rustspeed-gui"
