# Private-message encryption

`crates/chat-crypto` is this client's in-process Rust integration crate. It owns
contact policy, identities, verification and the `?SIG1` handshake and framing.
It uses libotr for OTRv3 and Signal's official Rust `libsignal-protocol` crate
for Signal cryptography. No Go helper or external encryption service is used.

## Build

Local engines are opt-in build features. Ordinary builds continue to support
WeeChat's native OTR and preserve existing local encryption requirements, but
cannot negotiate local encryption. They report unavailable engines explicitly.

For OTRv3, install libotr 4.1 and libgcrypt development files plus pkg-config:

```sh
# macOS, with Homebrew
brew install libotr libgcrypt pkg-config
# Debian/Ubuntu
sudo apt install libotr5-dev libgcrypt20-dev pkg-config
cargo build --release --features e2ee-otr
```

For Signal, use Rust 1.93.1 or later and install `protoc` (`brew install protobuf`
or `apt install protobuf-compiler`), then:

```sh
cargo build --release --features e2ee-otr,e2ee-signal
```

Signal is pinned to upstream commit
`10415b1cce9e96880e6c0161d0380ec133790efc` (v0.109.1), matching the Irkki reference.
The upstream crate is AGPL-3.0. Distributing a binary with `e2ee-signal` requires
the corresponding AGPL licensing and source distribution; its license is included
in `crates/chat-crypto/LICENSE-libsignal-AGPL-3.0`. The surrounding integration
source retains this repository's MIT/Apache license. The OTR C adapter is adapted
from Irkki under the included `LICENSE-Irkki`; libotr is dynamically linked.

Official 0.9.7 release packages enable both local engines. The release builds
compile pinned libotr, libgcrypt and libgpg-error shared libraries for each target
and bundle them with licenses and source links. macOS packages include universal
libraries; Linux packages use a relative library search path; Windows packages
include the DLLs beside the executable. Flatpak installs the libraries inside its
sandbox. A plain `cargo build` still leaves local engines opt-in. Signal-only
source builds do not depend on libotr.

## WeeChat relay

The client probes `GET /api/options/otr.look.bar_prefix` on connection. When the
development branch's native OTR configuration is present, `/otr` commands go to
WeeChat unchanged. An older WeeChat or missing plugin produces an explicit local
notice. Reconnect after loading the plugin to repeat the probe.

Use WeeChat's commands, for example `/otr start`, `/otr status`, `/otr trust` and
`/otr finish`. Encryption, keys and trust belong to WeeChat. The relay carries
decrypted content to this client; use TLS for that connection. Native delegation
does not depend on either local build feature. Signal over WeeChat relay is not
supported by this integration.

## Direct IRC, soju and Injected

Open a private nickname conversation, then use:

| Command | Effect |
|---|---|
| `/otr start` | Persist an encryption requirement and initiate OTRv3 |
| `/otr start signal` or `/signal start` | Initiate the `?SIG1` Signal handshake |
| `/otr status` | Show the session and peer fingerprint or safety number |
| `/otr verify <fingerprint or safety number>` | Verify after comparing over another trusted channel |
| `/otr trust` | Signal only: verify the safety number most recently shown, after comparison |
| `/otr distrust` | Revoke peer verification, cancel pending transmissions to that contact, and block sending until verified again; preserve encryption and plaintext protection |
| `/otr smp ask ["question"] <secret>` | OTR only: start authentication using a shared secret, optionally with a quoted question |
| `/otr smp respond <secret>` | OTR only: answer the peer's pending SMP request |
| `/otr smp abort` | OTR only: abort SMP without enabling plaintext |
| `/otr stop` or `/otr finish` | End the session; keep plaintext blocked |
| `/otr off` | Explicitly permit plaintext again; with Signal enabled, forget this peer's Signal identity and trust |

Both participants must verify before sending chat. OTR verification uses the
peer's complete 40-hex-digit fingerprint; spaces and letter case are accepted.
Signal verification uses a 60-digit safety number. Starting an encrypted session
does not verify identities. Identity changes are rejected until explicitly reset
and verified.

For OTR you may authenticate with SMP instead of comparing fingerprints:

```text
/otr smp ask our shared secret
```

The other person answers `/otr smp respond our shared secret`. The secret is
case-sensitive and may contain spaces. Use a secret established independently;
do not send it as a chat message. Matching shared secrets authenticate both sides.
With a question, use `/otr smp ask "Where did we meet?" "the old library"`.
Question mode authenticates the answerer to the person asking; the answerer must
ask their own question or compare fingerprints to authenticate the other side.
`/otr status` reports the resulting peer verification. SMP secrets are excluded
from input history (including aliases) and disconnected-send logs. Questions
are displayed to the peer. On WeeChat relay, these commands are delegated to
WeeChat's SMP implementation. Signal uses safety-number comparison and does not
support SMP.

`/otr distrust` preserves the known identity and encryption session but removes
verification, so a changed Signal identity is still rejected. It also aborts
pending OTR SMP authentication, preventing a delayed result from restoring trust.
Only `/otr off` explicitly permits plaintext.

Plain chat, `/me`, `/msg`, `/m` and `/query nick message` pass through the same
guard. Multi-target message sends are refused. While a network has protected
contacts, raw sends, notices, CTCP and unknown slash commands are conservatively
blocked; typing is suppressed for protected private conversations. A failed
handshake, disconnect, unavailable engine or storage failure never enables
plaintext fallback. Incoming plaintext in a protected query is marked
`[unencrypted]`; successfully decrypted messages are marked `[encrypted]`.
Those text labels report encryption, not independent identity verification;
check `/otr status` for verification.

Frames are bounded to 300 bytes and paced on the connection's encryption worker.
Injected applies its own API rate limits as well. Negotiation can take several
seconds. Ciphertext echoes are hidden. History frames are shown as placeholders
and never replayed into the current session; live frames older than a minute are
ignored. Injected must supply raw IRC events containing its `line` field, since
its ordinary message events omit protocol frames.

## Signal interoperability

The reference wire format is the Irkki `?SIG1` implementation:

```
?SIG1|<six-hex-digit-message-id>|<one-based-part>|<total-parts>|<chunk>
```

The assembled body is a packet letter (`Q`, `B`, `F` or `M`) followed by standard
base64. `Q` requests an interactive prekey bundle; `B` carries that bundle; `F`
and `M` carry libsignal prekey and ordinary ciphertext. Bundle fields are
little-endian 32-bit integers and length-prefixed key/signature blobs, matching
Irkki. The encrypted payload begins with hello/chat/ack/bye byte 1/2/3/4.
Safety numbers use libsignal fingerprint version 2, 5200 iterations, and the
serialized identity keys as stable identifiers. Both sides must be online for
the initial handshake. This does not connect to Signal Messenger or support
group encryption. Recognizing the prefix alone is insufficient: peers must
implement this same bundle format and handshake.

## Storage and validation

State is scoped by a hash of the connection profile identity and network under
`$XDG_CONFIG_HOME/weechat-rs/encryption`, or `~/.config/weechat-rs/encryption`
(`%APPDATA%/weechat-rs/encryption` on Windows). The profile hash includes configured
login/nick and address, and for Injected the API token's hash. Changing those
selects a new identity. No credentials appear in directory names.

Account directories are mode 0700 and state files mode 0600 on POSIX. Identity
files and Signal ratchet state contain private keys **unencrypted on disk**;
OS keychain encryption is not implemented. Writes are atomic and Signal state
is persisted before emitting ciphertext. An exclusive file lock prevents two
connections from using one identity concurrently. OTR session keys are ephemeral;
Signal sessions survive restart. Fingerprints, Signal verification and plaintext
requirements persist. Nick changes inherit the plaintext guard without copying
session keys or trust.

Tests cover paired OTRv3 and Signal sessions, verification gates, Signal replay
and identity-change rejection, persistence across restart, fragment bounds,
exclusive identities, plaintext bypass attempts and Injected raw-event routing.
The `interop_reference.py` probe additionally passed both handshake roles,
matching safety numbers and bidirectional encrypted chat against an independently
compiled copy of Irkki's C Signal adapter. Real bouncer sessions and packaged
clients have not yet been validated. This integration has not received a security
audit.
