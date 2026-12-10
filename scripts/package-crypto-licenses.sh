#!/usr/bin/env bash
# Include binary licensing and corresponding-source pointers in every release.
set -euo pipefail
dest=${1:?destination required}
prefix=${2:?native dependency prefix required}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
mkdir -p "$dest"
cp crates/chat-crypto/LICENSE-libsignal-AGPL-3.0 "$dest/LICENSE-AGPL-3.0.txt"
cp LICENSE-MIT LICENSE-APACHE crates/chat-crypto/LICENSE-Irkki "$dest/"
for stem in libgpg-error-1.62 libgcrypt-1.12.5 libotr-4.1.1; do
    cp "$prefix/share/weechatrs-crypto-licenses/$stem-"*.txt "$dest/"
done
cat > "$dest/SOURCE.txt" <<EOF
WeeChatRS $version release binaries include OTRv3 and Signal Protocol.
These binaries link Signal's AGPL-3.0 libsignal implementation and are
distributed under AGPL-3.0. Original WeeChatRS source files retain their
MIT OR Apache-2.0 licensing; the native OTR adapter is MIT-licensed.

Corresponding application source and reproducible build instructions:
https://github.com/rnocx/WeeChatRS/tree/v$version
https://github.com/rnocx/WeeChatRS/archive/refs/tags/v$version.tar.gz

Signal source (pinned in Cargo.lock):
https://github.com/signalapp/libsignal/tree/10415b1cce9e96880e6c0161d0380ec133790efc
Signal's transitive libraries and exact revisions are listed in Cargo.lock.

Unmodified, dynamically linked native dependency sources (LGPL):
https://otr.cypherpunks.ca/libotr-4.1.1.tar.gz
https://gnupg.org/ftp/gcrypt/libgcrypt/libgcrypt-1.12.5.tar.bz2
https://gnupg.org/ftp/gcrypt/libgpg-error/libgpg-error-1.62.tar.bz2
Checksums and build configuration: scripts/build-crypto-deps.sh in the source.
EOF
