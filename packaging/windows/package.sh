#!/usr/bin/env bash
set -euo pipefail
binary=${1:?binary required}
prefix=${2:?native prefix required}
version=${3:?version required}
out=${4:?output directory required}
arch=${5:-x86_64}
mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp "$binary" "$stage/weechat-rs.exe"
cp "$prefix/bin/"*.dll "$stage/"
scripts/package-crypto-licenses.sh "$stage/licenses" "$prefix"
out=$(cd "$out" && pwd -P)
(cd "$stage" && zip -qr "$out/WeeChatRS-$version-windows-$arch.zip" .)
