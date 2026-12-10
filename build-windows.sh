#!/usr/bin/env bash
set -euo pipefail

# Builds the Windows release zip from macOS or Linux.
#
#   ./build-windows.sh            x86_64, as released
#   ./build-windows.sh --aarch64  ARM64 instead (in a container, with llvm-mingw)
#   -> dist/windows/WeeChatRS-<version>-windows-<arch>.zip
#
# x86_64 uses the MinGW cross-compiler when it's installed, and otherwise builds in
# a container (Docker or Podman):
#   macOS          brew install mingw-w64
#   Fedora         sudo dnf install mingw64-gcc
#   Debian/Ubuntu  sudo apt-get install gcc-mingw-w64-x86-64

cd "$(dirname "$0")"

OUT_DIR="dist/windows"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
VERSION="$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)"

ARCH="x86_64"
for arg in "$@"; do
    case "$arg" in
        --x86|--x86_64) ARCH="x86_64" ;;
        --arm64|--aarch64) ARCH="aarch64" ;;
        *) echo "Usage: $0 [--x86_64|--aarch64]"; exit 1 ;;
    esac
done

if ! command -v zip >/dev/null; then
    echo "ERROR: zip not found; install it with your package manager"
    exit 1
fi
mkdir -p "${OUT_DIR}"
EXE="${OUT_DIR}/weechat-rs.exe"
rm -f "${EXE}"

# Build in a container from docker/Dockerfile.windows-<arch> and copy the .exe out.
build_in_container() {
    local engine
    if command -v docker >/dev/null; then engine=docker
    elif command -v podman >/dev/null; then engine=podman
    else
        echo "ERROR: needs the MinGW cross-compiler, or Docker or Podman (see the top of $0)"
        exit 1
    fi
    local image="weechat-rs-windows-${ARCH}-builder"
    echo "==> Building ${ARCH} with ${engine}..."
    "${engine}" build --pull -f "docker/Dockerfile.windows-${ARCH}" -t "${image}" .
    local cid
    cid=$("${engine}" create "${image}" /bin/true)
    "${engine}" cp "${cid}:/artifacts/." "${OUT_DIR}/"
    "${engine}" rm "${cid}" > /dev/null
}

if [ "${ARCH}" = "x86_64" ] && command -v x86_64-w64-mingw32-gcc >/dev/null; then
    echo "==> Building x86_64 with the MinGW cross-compiler..."
    rustup target add x86_64-pc-windows-gnu >/dev/null
    prefix="$PWD/${TARGET_DIR}/crypto/x86_64-pc-windows-gnu"
    CC=x86_64-w64-mingw32-gcc scripts/build-crypto-deps.sh "$prefix" x86_64-w64-mingw32
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
        PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_PATH="$prefix/lib/pkgconfig" \
        cargo build --locked --release --features e2ee-otr,e2ee-signal --target x86_64-pc-windows-gnu
    packaging/windows/package.sh "${TARGET_DIR}/x86_64-pc-windows-gnu/release/weechat-rs.exe" "$prefix" "$VERSION" "$OUT_DIR"
else
    build_in_container
fi

# The same zip the release workflow makes, with weechat-rs.exe in it.
ZIP="${OUT_DIR}/WeeChatRS-${VERSION}-windows-${ARCH}.zip"

echo ""
echo "==> Done: ${ZIP}"
ls -lh "${ZIP}"
