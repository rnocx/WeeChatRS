//! Signal cryptography comes exclusively from signalapp/libsignal. The bundle
//! encoding and interactive handshake match Irkki's ?SIG1 protocol.
use crate::{
    framing::{frames, Joiner},
    read, write, Event, Result,
};
use async_trait::async_trait;
use futures::executor::block_on;
use libsignal_protocol::*;
use rand09::{Rng, TryRngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};
type SResult<T> = std::result::Result<T, SignalProtocolError>;
fn address(peer: &str) -> ProtocolAddress {
    ProtocolAddress::new(peer.into(), 1u32.try_into().unwrap())
}
fn local() -> ProtocolAddress {
    address("irkki-local")
}
fn rng() -> impl rand09::RngCore + rand09::CryptoRng {
    rand09::rngs::OsRng.unwrap_err()
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Serialize, Deserialize)]
struct Identity {
    own: Vec<u8>,
    registration: u32,
    known: BTreeMap<String, Vec<u8>>,
}
#[async_trait(?Send)]
impl IdentityKeyStore for Identity {
    async fn get_identity_key_pair(&self) -> SResult<IdentityKeyPair> {
        IdentityKeyPair::try_from(self.own.as_slice())
    }
    async fn get_local_registration_id(&self) -> SResult<u32> {
        Ok(self.registration)
    }
    async fn save_identity(
        &mut self,
        a: &ProtocolAddress,
        k: &IdentityKey,
    ) -> SResult<IdentityChange> {
        if self
            .known
            .get(a.name())
            .is_some_and(|old| old.as_slice() != k.serialize().as_ref())
        {
            return Err(SignalProtocolError::UntrustedIdentity(a.clone()));
        }
        self.known.insert(a.name().into(), k.serialize().into_vec());
        Ok(IdentityChange::NewOrUnchanged)
    }
    async fn is_trusted_identity(
        &self,
        a: &ProtocolAddress,
        k: &IdentityKey,
        _: Direction,
    ) -> SResult<bool> {
        Ok(self
            .known
            .get(a.name())
            .is_none_or(|old| old.as_slice() == k.serialize().as_ref()))
    }
    async fn get_identity(&self, a: &ProtocolAddress) -> SResult<Option<IdentityKey>> {
        self.known
            .get(a.name())
            .map(|b| IdentityKey::try_from(b.as_slice()))
            .transpose()
    }
}
#[derive(Default, Serialize, Deserialize)]
struct Sessions(BTreeMap<String, Vec<u8>>);
#[async_trait(?Send)]
impl SessionStore for Sessions {
    async fn load_session(&self, a: &ProtocolAddress) -> SResult<Option<SessionRecord>> {
        self.0
            .get(a.name())
            .map(|b| SessionRecord::deserialize(b))
            .transpose()
    }
    async fn store_session(&mut self, a: &ProtocolAddress, r: &SessionRecord) -> SResult<()> {
        self.0.insert(a.name().into(), r.serialize()?);
        Ok(())
    }
}
#[derive(Default, Serialize, Deserialize)]
struct Prekeys(BTreeMap<u32, Vec<u8>>);
#[async_trait(?Send)]
impl PreKeyStore for Prekeys {
    async fn get_pre_key(&self, id: PreKeyId) -> SResult<PreKeyRecord> {
        PreKeyRecord::deserialize(
            self.0
                .get(&id.into())
                .ok_or(SignalProtocolError::InvalidPreKeyId)?,
        )
    }
    async fn save_pre_key(&mut self, id: PreKeyId, r: &PreKeyRecord) -> SResult<()> {
        self.0.insert(id.into(), r.serialize()?);
        Ok(())
    }
    async fn remove_pre_key(&mut self, id: PreKeyId) -> SResult<()> {
        self.0.remove(&id.into());
        Ok(())
    }
}
#[derive(Default, Serialize, Deserialize)]
struct Signed(BTreeMap<u32, Vec<u8>>);
#[async_trait(?Send)]
impl SignedPreKeyStore for Signed {
    async fn get_signed_pre_key(&self, id: SignedPreKeyId) -> SResult<SignedPreKeyRecord> {
        SignedPreKeyRecord::deserialize(
            self.0
                .get(&id.into())
                .ok_or(SignalProtocolError::InvalidSignedPreKeyId)?,
        )
    }
    async fn save_signed_pre_key(
        &mut self,
        id: SignedPreKeyId,
        r: &SignedPreKeyRecord,
    ) -> SResult<()> {
        self.0.insert(id.into(), r.serialize()?);
        Ok(())
    }
}
#[derive(Default, Serialize, Deserialize)]
struct Kyber(BTreeMap<u32, Vec<u8>>);
#[async_trait(?Send)]
impl KyberPreKeyStore for Kyber {
    async fn get_kyber_pre_key(&self, id: KyberPreKeyId) -> SResult<KyberPreKeyRecord> {
        KyberPreKeyRecord::deserialize(
            self.0
                .get(&id.into())
                .ok_or(SignalProtocolError::InvalidKyberPreKeyId)?,
        )
    }
    async fn save_kyber_pre_key(
        &mut self,
        id: KyberPreKeyId,
        r: &KyberPreKeyRecord,
    ) -> SResult<()> {
        self.0.insert(id.into(), r.serialize()?);
        Ok(())
    }
    async fn mark_kyber_pre_key_used(
        &mut self,
        id: KyberPreKeyId,
        _: SignedPreKeyId,
        _: &PublicKey,
    ) -> SResult<()> {
        self.0.remove(&id.into());
        Ok(())
    }
}
#[derive(Serialize, Deserialize)]
struct State {
    identity: Identity,
    sessions: Sessions,
    prekeys: Prekeys,
    signed: Signed,
    kyber: Kyber,
    next: u32,
    verified: BTreeMap<String, Vec<u8>>,
}
#[derive(Default)]
struct Peer {
    requested: Option<Instant>,
    offered: Option<Instant>,
    shown: Option<String>,
}
pub(crate) struct Signal {
    path: PathBuf,
    nick: String,
    state: State,
    peers: HashMap<String, Peer>,
    joiner: Joiner,
    poisoned: bool,
}
impl Signal {
    pub fn set_nick(&mut self, nick: &str) {
        self.nick = nick.to_ascii_lowercase();
    }
    pub fn open(path: PathBuf, nick: String) -> Result<Self> {
        let state = if let Some(b) = read(&path)? {
            serde_json::from_slice(&b).map_err(err)?
        } else {
            State {
                identity: Identity {
                    own: IdentityKeyPair::generate(&mut rng()).serialize().into_vec(),
                    registration: rng().random_range(1..16380),
                    known: BTreeMap::new(),
                },
                sessions: Sessions::default(),
                prekeys: Prekeys::default(),
                signed: Signed::default(),
                kyber: Kyber::default(),
                next: 1,
                verified: BTreeMap::new(),
            }
        };
        let mut s = Self {
            path,
            nick: nick.to_ascii_lowercase(),
            state,
            peers: HashMap::new(),
            joiner: Joiner::default(),
            poisoned: false,
        };
        s.save()?;
        Ok(s)
    }
    fn save(&mut self) -> Result<()> {
        if let Err(e) = write(&self.path, &serde_json::to_vec(&self.state).map_err(err)?) {
            self.poisoned = true;
            return Err(e);
        }
        Ok(())
    }
    fn identity_hash(&self, peer: &str) -> Option<Vec<u8>> {
        self.state
            .identity
            .known
            .get(peer)
            .map(|id| Sha256::digest(id).to_vec())
    }
    fn verified(&self, peer: &str) -> bool {
        self.identity_hash(peer)
            .is_some_and(|h| self.state.verified.get(peer) == Some(&h))
    }
    fn number(&self, peer: &str) -> Result<String> {
        let own = block_on(self.state.identity.get_identity_key_pair()).map_err(err)?;
        let remote = block_on(self.state.identity.get_identity(&address(peer)))
            .map_err(err)?
            .ok_or("No peer identity yet")?;
        Fingerprint::new(
            2,
            5200,
            &own.identity_key().serialize(),
            own.identity_key(),
            &remote.serialize(),
            &remote,
        )
        .map_err(err)?
        .display_string()
        .map_err(err)
    }
    fn status(&mut self, peer: &str) -> Result<Vec<Event>> {
        if !self.state.sessions.0.contains_key(peer) {
            return Ok(vec![Event::Notice(
                "Signal: no session; use /otr start signal. Plaintext is blocked".into(),
            )]);
        }
        let number = self.number(peer)?;
        self.peers.entry(peer.into()).or_default().shown = Some(number.clone());
        Ok(vec![Event::Notice(format!(
            "Signal {}: {}. Safety number: {}. Compare out of band before /otr trust",
            peer,
            if self.verified(peer) {
                "verified"
            } else {
                "UNVERIFIED"
            },
            number
                .as_bytes()
                .chunks(5)
                .map(|b| std::str::from_utf8(b).unwrap())
                .collect::<Vec<_>>()
                .join(" ")
        ))])
    }
    pub fn forget(&mut self, peer: &str) -> Result<()> {
        self.state.identity.known.remove(peer);
        self.state.verified.remove(peer);
        self.state.sessions.0.remove(peer);
        self.save()
    }
    fn wire(&self, peer: &str, kind: u8, payload: &[u8], budget: usize) -> Result<Vec<Event>> {
        Ok(frames(kind, payload, budget)?
            .into_iter()
            .map(|text| Event::Wire {
                peer: peer.into(),
                text,
            })
            .collect())
    }
    fn encrypt(&mut self, peer: &str, payload: &[u8], budget: usize) -> Result<Vec<Event>> {
        let s = &mut self.state;
        let ct = block_on(message_encrypt(
            payload,
            &address(peer),
            &local(),
            &mut s.sessions,
            &mut s.identity,
            SystemTime::now(),
            &mut rng(),
        ))
        .map_err(err)?;
        self.save()?;
        let kind = match ct {
            CiphertextMessage::PreKeySignalMessage(_) => b'F',
            CiphertextMessage::SignalMessage(_) => b'M',
            _ => return Err("Unexpected Signal ciphertext type".into()),
        };
        self.wire(peer, kind, ct.serialize(), budget)
    }
    pub fn run(&mut self, op: &str, peer: &str, text: &str, budget: usize) -> Result<Vec<Event>> {
        if self.poisoned {
            return Err("Signal storage failed; reconnect before using this identity".into());
        }
        match op {
            "start" => {
                if self.state.sessions.0.contains_key(peer) {
                    return self.status(peer);
                }
                self.peers.entry(peer.into()).or_default().requested = Some(Instant::now());
                self.wire(peer, b'Q', &[], budget)
            }
            "status" => self.status(peer),
            "distrust" => {
                self.state.verified.remove(peer);
                if let Some(p) = self.peers.get_mut(peer) {
                    p.shown = None;
                }
                self.save()?;
                Ok(vec![Event::Notice("Signal verification revoked; sending is blocked. Run /otr status and compare the safety number again before verifying".into())])
            }
            "trust" | "verify" => {
                let number = self.number(peer)?;
                let provided = if op == "trust" {
                    self.peers
                        .get(peer)
                        .and_then(|p| p.shown.clone())
                        .ok_or("Run /otr status and compare the safety number first")?
                } else {
                    text.chars().filter(|c| !c.is_ascii_whitespace()).collect()
                };
                if provided != number {
                    return Err("Safety number does not match; trust unchanged".into());
                }
                let h = self.identity_hash(peer).ok_or("No peer identity")?;
                self.state.verified.insert(peer.into(), h);
                self.save()?;
                self.status(peer)
            }
            "send" => {
                if !self.verified(peer) {
                    return Err("Compare and verify the Signal safety number before sending".into());
                }
                let mut payload = vec![2];
                payload.extend_from_slice(text.as_bytes());
                self.encrypt(peer, &payload, budget)
            }
            "stop" => {
                let out = if self.state.sessions.0.contains_key(peer) {
                    self.encrypt(peer, &[4], budget)?
                } else {
                    vec![]
                };
                self.state.sessions.0.remove(peer);
                self.peers.remove(peer);
                self.save()?;
                Ok(out)
            }
            "receive" => self.receive(peer, text, budget),
            _ => Err("Unknown Signal operation".into()),
        }
    }
    fn receive(&mut self, peer: &str, text: &str, budget: usize) -> Result<Vec<Event>> {
        let Some((kind, raw)) = self.joiner.push(peer, text, Instant::now())? else {
            return Ok(vec![]);
        };
        match kind {
            b'Q' => {
                if !raw.is_empty() {
                    return Err("Invalid Signal query".into());
                }
                let p = self.peers.entry(peer.into()).or_default();
                if p.requested
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(120))
                    && !self.nick.is_empty()
                    && self.nick.as_str() < peer
                {
                    return Ok(vec![]);
                }
                if p.offered
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(20))
                {
                    return Ok(vec![]);
                }
                p.offered = Some(Instant::now());
                p.requested = None;
                let bundle = self.bundle()?;
                self.save()?;
                self.wire(peer, b'B', &bundle, budget)
            }
            b'B' => {
                let p = self.peers.entry(peer.into()).or_default();
                if !p
                    .requested
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(120))
                {
                    return Ok(vec![]);
                }
                p.requested = None;
                let bundle = decode_bundle(&raw)?;
                let s = &mut self.state;
                block_on(process_prekey_bundle(
                    &address(peer),
                    &local(),
                    &mut s.sessions,
                    &mut s.identity,
                    &bundle,
                    SystemTime::now(),
                    &mut rng(),
                ))
                .map_err(err)?;
                let mut out = self.encrypt(peer, &[1], budget)?;
                out.extend(self.status(peer)?);
                Ok(out)
            }
            b'F' | b'M' => {
                let ct = if kind == b'F' {
                    CiphertextMessage::PreKeySignalMessage(
                        PreKeySignalMessage::try_from(raw.as_slice()).map_err(err)?,
                    )
                } else {
                    CiphertextMessage::SignalMessage(
                        SignalMessage::try_from(raw.as_slice()).map_err(err)?,
                    )
                };
                let s = &mut self.state;
                let plain = block_on(message_decrypt(
                    &ct,
                    &address(peer),
                    &local(),
                    &mut s.sessions,
                    &mut s.identity,
                    &mut s.prekeys,
                    &s.signed,
                    &mut s.kyber,
                    &mut rng(),
                ))
                .map_err(err)?;
                self.save()?;
                match plain.first() {
                    Some(1) => {
                        let mut out = self.encrypt(peer, &[3], budget)?;
                        out.extend(self.status(peer)?);
                        Ok(out)
                    }
                    Some(3) => Ok(vec![]),
                    Some(4) => {
                        self.state.sessions.0.remove(peer);
                        self.save()?;
                        Ok(vec![Event::Notice(
                            "Peer ended Signal session; plaintext remains blocked".into(),
                        )])
                    }
                    Some(2) => {
                        let text = String::from_utf8(plain[1..].to_vec()).map_err(err)?;
                        if text.contains(['\r', '\n', '\0']) {
                            return Err("Invalid decrypted text".into());
                        }
                        Ok(vec![Event::Plain {
                            text,
                            encrypted: true,
                        }])
                    }
                    _ => Err("Unknown encrypted Signal payload".into()),
                }
            }
            _ => Err("Unknown Signal packet".into()),
        }
    }
    fn bundle(&mut self) -> Result<Vec<u8>> {
        let own = block_on(self.state.identity.get_identity_key_pair()).map_err(err)?;
        let id = self.state.next;
        self.state.next = id.checked_add(3).ok_or("Prekey IDs exhausted")?;
        let pk = KeyPair::generate(&mut rng());
        let spk = KeyPair::generate(&mut rng());
        let sig = own
            .private_key()
            .calculate_signature(&spk.public_key.serialize(), &mut rng())
            .map_err(err)?;
        let signed = SignedPreKeyRecord::new(
            (id + 1).into(),
            Timestamp::from_epoch_millis(
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_err(err)?
                    .as_millis() as u64,
            ),
            &spk,
            &sig,
        );
        let kyber = KyberPreKeyRecord::generate(
            kem::KeyType::Kyber1024,
            (id + 2).into(),
            own.private_key(),
        )
        .map_err(err)?;
        block_on(
            self.state
                .prekeys
                .save_pre_key(id.into(), &PreKeyRecord::new(id.into(), &pk)),
        )
        .map_err(err)?;
        block_on(
            self.state
                .signed
                .save_signed_pre_key((id + 1).into(), &signed),
        )
        .map_err(err)?;
        block_on(self.state.kyber.save_kyber_pre_key((id + 2).into(), &kyber)).map_err(err)?;
        // Keep enough previous bundles for concurrent handshakes, with bounded storage.
        for map in [
            &mut self.state.prekeys.0,
            &mut self.state.signed.0,
            &mut self.state.kyber.0,
        ] {
            while map.len() > 16 {
                map.pop_first();
            }
        }
        let mut out = Vec::new();
        put_u32(&mut out, self.state.identity.registration);
        put_u32(&mut out, 1);
        put_u32(&mut out, id);
        put_blob(&mut out, &pk.public_key.serialize());
        put_u32(&mut out, id + 1);
        put_blob(&mut out, &spk.public_key.serialize());
        put_blob(&mut out, &sig);
        put_blob(&mut out, &own.identity_key().serialize());
        put_u32(&mut out, id + 2);
        put_blob(&mut out, &kyber.public_key().map_err(err)?.serialize());
        put_blob(&mut out, &kyber.signature().map_err(err)?);
        Ok(out)
    }
}
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes())
}
fn put_blob(out: &mut Vec<u8>, v: &[u8]) {
    put_u32(out, v.len() as u32);
    out.extend_from_slice(v)
}
fn decode_bundle(mut b: &[u8]) -> Result<PreKeyBundle> {
    fn u32(b: &mut &[u8]) -> Result<u32> {
        if b.len() < 4 {
            return Err("Truncated Signal bundle".into());
        }
        let (n, r) = b.split_at(4);
        *b = r;
        Ok(u32::from_le_bytes(n.try_into().unwrap()))
    }
    fn blob<'a>(b: &mut &'a [u8]) -> Result<&'a [u8]> {
        let n = u32(b)? as usize;
        if n > b.len() {
            return Err("Truncated Signal bundle".into());
        }
        let (v, r) = b.split_at(n);
        *b = r;
        Ok(v)
    }
    let reg = u32(&mut b)?;
    let dev = u32(&mut b)?;
    if dev != 1 {
        return Err("Unsupported Signal device ID".into());
    }
    let pid = u32(&mut b)?;
    let pk = PublicKey::deserialize(blob(&mut b)?).map_err(err)?;
    let sid = u32(&mut b)?;
    let spk = PublicKey::deserialize(blob(&mut b)?).map_err(err)?;
    let sig = blob(&mut b)?.to_vec();
    let identity = IdentityKey::try_from(blob(&mut b)?).map_err(err)?;
    let kid = u32(&mut b)?;
    let kp = kem::PublicKey::deserialize(blob(&mut b)?).map_err(err)?;
    let ksig = blob(&mut b)?.to_vec();
    if !b.is_empty() {
        return Err("Trailing Signal bundle data".into());
    }
    PreKeyBundle::new(
        reg,
        dev.try_into().map_err(err)?,
        Some((pid.into(), pk)),
        sid.into(),
        spk,
        sig,
        kid.into(),
        kp,
        ksig,
        identity,
    )
    .map_err(err)
}
