#!/usr/bin/env bash
# Build a pinned, shared libotr dependency chain for one release target.
# Usage: CC=... CFLAGS=... scripts/build-crypto-deps.sh PREFIX [AUTOCONF-HOST]
set -euo pipefail
prefix_arg=${1:?installation prefix required}
host=${2:-}
if [[ "$host" == *mingw* ]] && [ "$(uname -s)" = Darwin ]; then
    command -v gsed >/dev/null || { echo "Install gnu-sed to cross-build Windows libraries on macOS" >&2; exit 1; }
    export SED=gsed
fi
mkdir -p "$prefix_arg"
prefix=$(cd "$prefix_arg" && pwd -P)
stamp=.weechatrs-crypto-v2
if [[ "$host" == *mingw* ]]; then stamp=.weechatrs-crypto-windows-v5; fi
if [[ "$host" == *linux* ]]; then stamp=.weechatrs-crypto-linux-v3; fi
if [ -f "$prefix/$stamp" ]; then exit 0; fi
if [[ "$host" == *mingw* ]]; then
    command -v msgfmt >/dev/null || { echo "Install gettext (msgfmt) to build Windows crypto libraries" >&2; exit 1; }
fi
cache=${CRYPTO_SOURCE_CACHE:-"$PWD/target/crypto-sources"}
mkdir -p "$cache"
cache=$(cd "$cache" && pwd -P)
work=$(mktemp -d)
cleanup() { if [ "${CRYPTO_KEEP_WORK:-0}" = 1 ]; then echo "Native dependency build directory: $work"; else rm -rf "$work"; fi; }
trap cleanup EXIT
export PATH="$prefix/bin:$PATH"
export PKG_CONFIG_PATH="$prefix/lib/pkgconfig"
export PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig"
export PKG_CONFIG_ALLOW_CROSS=1
export CFLAGS="${CFLAGS:--O2 -fPIC}"
if [[ "${CC:-}" == *zig* ]]; then
    # Zig enables UBSan by default. These shared libraries must not depend on
    # Zig's executable-only sanitizer runtime.
    export CFLAGS="$CFLAGS -fno-sanitize=all"
fi
export CPPFLAGS="-I$prefix/include ${CPPFLAGS:-}"
export LDFLAGS="-L$prefix/lib ${LDFLAGS:-}"
export CC_FOR_BUILD=${CC_FOR_BUILD:-cc}
export lt_cv_sys_max_cmd_len=32768
args=(--prefix="$prefix" --enable-shared --disable-static --disable-dependency-tracking)
if [ -n "$host" ]; then args+=(--host="$host"); fi
mkdir -p "$prefix/share/weechatrs-crypto-licenses"
build() {
    local name=$1 archive=$2 url=$3 sha=$4
    shift 4
    if [ ! -f "$cache/$archive" ]; then curl --fail --location --retry 3 "$url" -o "$cache/$archive"; fi
    python3 - "$cache/$archive" "$sha" <<'PY'
import hashlib,sys
with open(sys.argv[1],'rb') as f: actual=hashlib.sha256(f.read()).hexdigest()
if actual != sys.argv[2]: raise SystemExit('Native dependency checksum mismatch: '+sys.argv[1])
PY
    tar -xf "$cache/$archive" -C "$work"
    (
        cd "$work/$name"
        if [[ "$host" == *mingw* ]] && [[ "$name" == libotr-* ]]; then
            # libotr adds -fstack-protector-all to compilation, but omits it
            # from the link. Include GCC's runtime statically in the DLL.
            ssp=$(${CC:-cc} -print-file-name=libssp.a)
            # Pass the archive to the linker directly: old libtool otherwise
            # discards static archives when producing a Windows shared library.
            if [ -f "$ssp" ]; then export LIBS="${LIBS:-} -Wl,$ssp"; fi
        fi
        ./configure "${args[@]}" "$@" || { cat config.log >&2; exit 1; }
        make_args=(V=1)
        # Only the library is shipped. libotr's old Linux-only regression
        # executable does not build with modern socket headers.
        if [[ "$name" == libotr-* ]]; then make_args+=(SUBDIRS=src); fi
        if [[ "$host" == *mingw* ]] && [[ "$name" == libotr-* ]]; then
            # libotr 4.1.1 predates the required Windows libtool flag. Without
            # it libtool silently substitutes a static archive for the DLL.
            flags=$(sed -n 's/^libotr_la_LDFLAGS = //p' src/Makefile)
            make_args+=("libotr_la_LDFLAGS=-no-undefined $flags")
        fi
        make -j"${CRYPTO_BUILD_JOBS:-2}" "${make_args[@]}"
        make install "${make_args[@]}"
        cp COPYING.LIB "$prefix/share/weechatrs-crypto-licenses/$name-LGPL.txt"
        for notice in AUTHORS LICENSES; do
            if [ -f "$notice" ]; then cp "$notice" "$prefix/share/weechatrs-crypto-licenses/$name-$notice.txt"; fi
        done
    )
}
build libgpg-error-1.62 libgpg-error-1.62.tar.bz2 \
    https://gnupg.org/ftp/gcrypt/libgpg-error/libgpg-error-1.62.tar.bz2 \
    d83366a8b18ed79fcd8225bf5711bf7091edde40728b6a490b8ad0a7c012efd7 \
    --disable-doc --disable-tests --disable-nls --disable-languages
build libgcrypt-1.12.5 libgcrypt-1.12.5.tar.bz2 \
    https://gnupg.org/ftp/gcrypt/libgcrypt/libgcrypt-1.12.5.tar.bz2 \
    e44f3071bd66b6b06b7982af42bef28001984f7ea240f9fa74b575202686cbdd \
    --disable-doc --disable-tests --disable-asm --with-libgpg-error-prefix="$prefix"
build libotr-4.1.1 libotr-4.1.1.tar.gz \
    https://otr.cypherpunks.ca/libotr-4.1.1.tar.gz \
    8b3b182424251067a952fb4e6c7b95a21e644fbb27fbd5f8af2b2ed87ca419f5 \
    --with-libgcrypt-prefix="$prefix"
touch "$prefix/$stamp"
