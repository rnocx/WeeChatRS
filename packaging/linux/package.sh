#!/usr/bin/env sh
# Zip a Linux build with its desktop entry, icons and a per-user install.sh, so the
# app gets a proper launcher/dock icon (Wayland matches app_id "weechatrs").
# Used by build-linux.sh and the GitHub release workflow; run from the repo root.
#
#   packaging/linux/package.sh <binary> <arch> <version> <out dir>
#     -> <out dir>/WeeChatRS-<version>-linux-<arch>.zip
set -eu

bin="$1"
arch="$2"
version="$3"
out_dir="$4"

name="WeeChatRS-${version}-linux-${arch}"
stage="${out_dir}/${name}"
rm -rf "${stage}" "${stage}.zip"
mkdir -p "${stage}/icons/256x256" "${stage}/icons/512x512"
install -m755 "${bin}" "${stage}/weechat-rs"
prefix=${CRYPTO_PREFIX:?CRYPTO_PREFIX must name the release native libraries}
mkdir -p "$stage/lib"
for library in libotr.so.5 libgcrypt.so.20 libgpg-error.so.0; do
    cp -L "$prefix/lib/$library" "$stage/lib/$library"
    chmod u+w "$stage/lib/$library"
    patchelf --set-rpath '$ORIGIN' "$stage/lib/$library"
done
patchelf --set-rpath '$ORIGIN/lib' "$stage/weechat-rs"
scripts/package-crypto-licenses.sh "$stage/licenses" "$prefix"
# Resolve against the packaged copies, without the build environment helping.
env -u LD_LIBRARY_PATH ldd "$stage/weechat-rs" > "$stage/dependencies.txt"
if grep -q 'not found' "$stage/dependencies.txt"; then cat "$stage/dependencies.txt"; exit 1; fi
if grep -E 'libotr|libgcrypt|libgpg-error' "$stage/dependencies.txt" | grep -v "$stage/lib/"; then
    echo "Crypto libraries resolved outside the package" >&2; exit 1
fi
rm "$stage/dependencies.txt"
install -m644 packaging/linux/weechatrs.desktop "${stage}/"
install -m755 packaging/linux/install.sh "${stage}/"
install -m644 assets/icon.iconset/icon_256x256.png "${stage}/icons/256x256/weechatrs.png"
install -m644 assets/icon.iconset/icon_512x512.png "${stage}/icons/512x512/weechatrs.png"
(cd "${out_dir}" && zip -qr "${name}.zip" "${name}")
rm -rf "${stage}"
echo "    Packaged: ${stage}.zip"
