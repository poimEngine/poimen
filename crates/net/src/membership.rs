//! Who belongs to the network, without a server in the middle (#241, A25 and A26).
//!
//! The machine that creates a network is its **authority**. It alone signs the membership list, a
//! small document with an `epoch` that only goes up. Every other machine pins the authority's key
//! when it joins, keeps the newest list it has verified, and applies it on its own: a machine that
//! was removed is refused by every peer that has seen the list, whether or not the authority is
//! reachable, and the list can reach a peer through any other peer because only the signature
//! matters, not who forwarded it.
//!
//! Joining uses a one-use invitation the authority makes and consumes. The authority stores only a
//! hash of the token, so a copy of its state does not let anyone join.
//!
//! This module is rules only: no sockets, no files. The caller persists the states and the clock
//! is passed in, so every rule is tested directly.
use iroh::{PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::Mutex;

pub const VERSION: u32 = 1;
/// How long an invitation works (A26).
pub const INVITE_TTL_SECS: u64 = 15 * 60;
const MAX_MEMBERS: usize = 256;
const MAX_REVOKED: usize = 1024;
const MAX_INVITES: usize = 64;
const DOMAIN: &[u8] = b"poimen/membership/v1\0";
const INVITE_PREFIX: &str = "poimen-invite-1:";

/// The list. Members and revoked ids are sorted, unique and disjoint, so one list has one text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Membership {
    pub version: u32,
    pub network_id: String,
    pub epoch: u64,
    /// The authority's id: also the key that signs.
    pub authority: String,
    pub members: Vec<String>,
    /// Removed for good: an id here never comes back (a returning machine needs a new key).
    pub revoked: Vec<String>,
}

/// A list as it travels: the exact text that was signed, and the signature over it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signed {
    pub payload: String,
    pub signature: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reject {
    BadSignature,
    Malformed(String),
    WrongNetwork,
    WrongAuthority,
    /// An older list than the one already held.
    Rollback {
        have: u64,
        got: u64,
    },
    /// A different list for an epoch already held.
    Conflict {
        epoch: u64,
    },
    /// A list that brings back an id that was revoked.
    Unrevoked(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum JoinError {
    /// No such invitation, or it was already used.
    UnknownOrUsed,
    Expired,
    InvalidMember,
    AlreadyMember,
    Revoked,
    Full,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RevokeError {
    InvalidMember,
    /// The authority cannot remove itself: hand the network over instead.
    Authority,
    Full,
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn strictly_sorted(list: &[String]) -> bool {
    list.windows(2).all(|w| w[0] < w[1])
}

impl Membership {
    fn check(&self) -> Result<(), Reject> {
        let bad = |m: &str| Err(Reject::Malformed(m.to_string()));
        if self.version != VERSION {
            return bad("unsupported version");
        }
        if self.epoch == 0 || self.network_id.is_empty() || self.network_id.len() > 64 {
            return bad("epoch or network id");
        }
        if !valid_id(&self.authority)
            || self.members.len() > MAX_MEMBERS
            || self.revoked.len() > MAX_REVOKED
            || !self
                .members
                .iter()
                .chain(&self.revoked)
                .all(|i| valid_id(i))
            || !strictly_sorted(&self.members)
            || !strictly_sorted(&self.revoked)
        {
            return bad("ids must be valid, sorted and unique");
        }
        if self
            .members
            .iter()
            .any(|m| self.revoked.binary_search(m).is_ok())
        {
            return bad("a member is also revoked");
        }
        if self.members.binary_search(&self.authority).is_err() {
            return bad("the authority is not a member");
        }
        Ok(())
    }
}

fn digest(payload: &str) -> Vec<u8> {
    let mut message = DOMAIN.to_vec();
    message.extend_from_slice(payload.as_bytes());
    message
}

fn encode(signature: &Signature) -> String {
    signature
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn decode(text: &str) -> Option<Signature> {
    if text.len() != Signature::LENGTH * 2 || !text.is_ascii() {
        return None;
    }
    let mut bytes = [0u8; Signature::LENGTH];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(Signature::from_bytes(&bytes))
}

fn sign(key: &SecretKey, list: &Membership) -> Signed {
    let payload = serde_json::to_string(list).expect("a membership always serializes");
    let signature = encode(&key.sign(&digest(&payload)));
    Signed { payload, signature }
}

/// Check the signature against `authority` and parse the list. Nothing else is decided here.
fn verify(signed: &Signed, authority: &PublicKey) -> Result<Membership, Reject> {
    let signature = decode(&signed.signature).ok_or(Reject::BadSignature)?;
    authority
        .verify(&digest(&signed.payload), &signature)
        .map_err(|_| Reject::BadSignature)?;
    let list: Membership =
        serde_json::from_str(&signed.payload).map_err(|e| Reject::Malformed(e.to_string()))?;
    list.check()?;
    Ok(list)
}

fn public(id: &str) -> Option<PublicKey> {
    let mut bytes = [0u8; 32];
    if !valid_id(id) {
        return None;
    }
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&id[i * 2..i * 2 + 2], 16).ok()?;
    }
    PublicKey::from_bytes(&bytes).ok()
}

// --- A machine that follows a network -------------------------------------------------------

/// What a machine keeps about a network it belongs to. Persist it, restore it, and `accept` every
/// list that arrives from any peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    network_id: String,
    authority: String,
    latest: Signed,
    #[serde(skip)]
    list: Option<Membership>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A newer list replaced the one held.
    Updated,
    /// The same list again.
    Same,
}

impl Registry {
    /// Join with the first list, checked against the authority's key and the network id that the
    /// invitation carried (and whose fingerprint the user compared by another channel).
    pub fn join(first: &Signed, authority: &str, network_id: &str) -> Result<Self, Reject> {
        let key = public(authority).ok_or(Reject::WrongAuthority)?;
        let list = verify(first, &key)?;
        if list.authority != authority {
            return Err(Reject::WrongAuthority);
        }
        if list.network_id != network_id {
            return Err(Reject::WrongNetwork);
        }
        Ok(Self {
            network_id: network_id.to_owned(),
            authority: authority.to_owned(),
            latest: first.clone(),
            list: Some(list),
        })
    }

    /// Rebuild after a restart, checking the stored list again.
    pub fn restore(mut self) -> Result<Self, Reject> {
        let key = public(&self.authority).ok_or(Reject::WrongAuthority)?;
        let list = verify(&self.latest, &key)?;
        if list.authority != self.authority || list.network_id != self.network_id {
            return Err(Reject::WrongNetwork);
        }
        self.list = Some(list);
        Ok(self)
    }

    fn current(&self) -> &Membership {
        self.list
            .as_ref()
            .expect("a registry is built through join or restore")
    }

    /// Take a list from anyone. The signature decides, never who sent it.
    pub fn accept(&mut self, signed: &Signed) -> Result<Outcome, Reject> {
        let key = public(&self.authority).ok_or(Reject::WrongAuthority)?;
        let list = verify(signed, &key)?;
        if list.authority != self.authority {
            return Err(Reject::WrongAuthority);
        }
        if list.network_id != self.network_id {
            return Err(Reject::WrongNetwork);
        }
        let have = self.current();
        if list.epoch < have.epoch {
            return Err(Reject::Rollback {
                have: have.epoch,
                got: list.epoch,
            });
        }
        if list.epoch == have.epoch {
            return if signed.payload == self.latest.payload {
                Ok(Outcome::Same)
            } else {
                Err(Reject::Conflict { epoch: list.epoch })
            };
        }
        // A revoked id never returns, whatever the epoch.
        if let Some(back) = have
            .revoked
            .iter()
            .find(|r| list.revoked.binary_search(r).is_err())
        {
            return Err(Reject::Unrevoked(back.clone()));
        }
        self.latest = signed.clone();
        self.list = Some(list);
        Ok(Outcome::Updated)
    }

    pub fn epoch(&self) -> u64 {
        self.current().epoch
    }

    pub fn is_member(&self, id: &str) -> bool {
        self.current().members.binary_search(&id.to_owned()).is_ok()
    }

    pub fn members(&self) -> &[String] {
        &self.current().members
    }

    /// The pinned authority's id.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// The newest verified list, to hand to a peer that has an older one.
    pub fn latest(&self) -> &Signed {
        &self.latest
    }
}

// --- The machine that created the network ---------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invitation {
    /// Secret. Shown once, never stored by the authority.
    pub token: String,
    /// The only machine that may use it: the authority admits that key, and no other, to join.
    pub member: String,
    pub network_id: String,
    /// The authority's id, to pin and to compare by another channel.
    pub authority: String,
    pub expires_at: u64,
    /// Where to reach the authority: relay URLs and direct addresses. Hints, not trust: the
    /// authority's key is what is pinned.
    #[serde(default)]
    pub relays: Vec<String>,
    #[serde(default)]
    pub addresses: Vec<String>,
}

impl Invitation {
    /// An open invitation is not for one key: whoever holds it can ask to join, and a person on the
    /// authority's side must approve after comparing the code both machines show.
    pub fn is_open(&self) -> bool {
        self.member.is_empty()
    }

    /// One line to copy to the other machine (hexadecimal of the JSON).
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("an invitation serializes");
        let mut out = String::from(INVITE_PREFIX);
        out.extend(json.iter().map(|b| format!("{b:02x}")));
        out
    }

    pub fn decode(text: &str) -> Option<Self> {
        let hex = text.trim().strip_prefix(INVITE_PREFIX)?;
        if hex.len() % 2 != 0 || hex.len() > 8192 || !hex.is_ascii() {
            return None;
        }
        let bytes: Option<Vec<u8>> = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
            .collect();
        serde_json::from_slice(&bytes?).ok()
    }
}

/// What the authority persists (with its key kept apart). Holds hashes of open invitations only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityState {
    pub current: Membership,
    /// (hash of the token, the machine it is for, expiry).
    pub invites: Vec<(String, String, u64)>,
}

pub struct Authority {
    key: SecretKey,
    state: Mutex<AuthorityState>,
}

/// The code two machines show while pairing: six digits derived from the secret, the authority and
/// the joining machine's key, so a person can check by another channel that the machine asking to
/// join is the one in front of them. Someone who only holds the invitation line gets another code.
pub fn pairing_code(token: &str, authority: &str, member: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"poimen/pairing/v1\0");
    for part in [token, authority, member] {
        h.update((part.len() as u32).to_be_bytes());
        h.update(part.as_bytes());
    }
    let d = h.finalize();
    let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000;
    format!("{:03}-{:03}", n / 1000, n % 1000)
}

fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Authority {
    /// Start a network: epoch 1 with the authority as its only member.
    pub fn create(key: SecretKey, network_id: &str) -> Result<(Self, Signed), Reject> {
        let id = key.public().to_string();
        let current = Membership {
            version: VERSION,
            network_id: network_id.to_owned(),
            epoch: 1,
            authority: id.clone(),
            members: vec![id],
            revoked: vec![],
        };
        current.check()?;
        let first = sign(&key, &current);
        Ok((
            Self {
                key,
                state: Mutex::new(AuthorityState {
                    current,
                    invites: vec![],
                }),
            },
            first,
        ))
    }

    pub fn restore(key: SecretKey, state: AuthorityState) -> Result<Self, Reject> {
        state.current.check()?;
        if state.current.authority != key.public().to_string() {
            return Err(Reject::WrongAuthority);
        }
        Ok(Self {
            key,
            state: Mutex::new(state),
        })
    }

    pub fn state(&self) -> AuthorityState {
        self.lock().clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AuthorityState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn current(&self) -> Signed {
        sign(&self.key, &self.lock().current)
    }

    /// Make an open invitation: for whichever machine holds it, but only after approval. The
    /// token is single use like any other; asking to join does not consume it, approving does.
    pub fn invite_open(&self, now: u64) -> Invitation {
        let token: String = SecretKey::generate()
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut state = self.lock();
        state.invites.retain(|(_, _, expires)| *expires > now);
        if state.invites.len() >= MAX_INVITES {
            state.invites.remove(0);
        }
        let expires_at = now + INVITE_TTL_SECS;
        state
            .invites
            .push((hash(&token), String::new(), expires_at));
        Invitation {
            token,
            member: String::new(),
            network_id: state.current.network_id.clone(),
            authority: state.current.authority.clone(),
            expires_at,
            relays: vec![],
            addresses: vec![],
        }
    }

    /// Check a request to join with an open invitation, without consuming it. The caller shows the
    /// pairing code and, once a person approves, calls [`Authority::join`].
    pub fn request(&self, token: &str, member: &str, now: u64) -> Result<(), JoinError> {
        if !valid_id(member) {
            return Err(JoinError::InvalidMember);
        }
        let mut state = self.lock();
        let digest = hash(token);
        let at = state
            .invites
            .iter()
            .position(|(h, _, _)| *h == digest)
            .ok_or(JoinError::UnknownOrUsed)?;
        if !state.invites[at].1.is_empty() {
            // Made for one key: it joins without approval, never through a request.
            return Err(JoinError::InvalidMember);
        }
        if state.invites[at].2 <= now {
            state.invites.remove(at);
            return Err(JoinError::Expired);
        }
        let list = &state.current;
        if list.revoked.binary_search(&member.to_owned()).is_ok() {
            return Err(JoinError::Revoked);
        }
        if list.members.binary_search(&member.to_owned()).is_ok() {
            return Err(JoinError::AlreadyMember);
        }
        if list.members.len() >= MAX_MEMBERS {
            return Err(JoinError::Full);
        }
        Ok(())
    }

    /// Make a one-use invitation for `member`, valid for [`INVITE_TTL_SECS`]. `now` is Unix seconds.
    pub fn invite(&self, member: &str, now: u64) -> Result<Invitation, JoinError> {
        if !valid_id(member) {
            return Err(JoinError::InvalidMember);
        }
        let token: String = SecretKey::generate()
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut state = self.lock();
        // A removed machine is never invited again, so it is never admitted to try.
        if state
            .current
            .revoked
            .binary_search(&member.to_owned())
            .is_ok()
        {
            return Err(JoinError::Revoked);
        }
        state.invites.retain(|(_, _, expires)| *expires > now);
        if state.invites.len() >= MAX_INVITES {
            // The oldest goes: an authority that is asked for invitations all day keeps the newest.
            state.invites.remove(0);
        }
        let expires_at = now + INVITE_TTL_SECS;
        state
            .invites
            .push((hash(&token), member.to_owned(), expires_at));
        Ok(Invitation {
            token,
            member: member.to_owned(),
            network_id: state.current.network_id.clone(),
            authority: state.current.authority.clone(),
            expires_at,
            relays: vec![],
            addresses: vec![],
        })
    }

    /// Consume an invitation and add `member`. Two joins with one token: exactly one succeeds,
    /// because the check and the removal happen under one lock.
    pub fn join(&self, token: &str, member: &str, now: u64) -> Result<Signed, JoinError> {
        if !valid_id(member) {
            return Err(JoinError::InvalidMember);
        }
        let mut state = self.lock();
        let digest = hash(token);
        let at = state
            .invites
            .iter()
            .position(|(h, _, _)| *h == digest)
            .ok_or(JoinError::UnknownOrUsed)?;
        // An invitation is for one machine: another key cannot use it, and does not burn it. An
        // open one is for whoever was approved.
        if !state.invites[at].1.is_empty() && state.invites[at].1 != member {
            return Err(JoinError::InvalidMember);
        }
        if state.invites[at].2 <= now {
            state.invites.remove(at);
            return Err(JoinError::Expired);
        }
        let list = &state.current;
        if list.revoked.binary_search(&member.to_owned()).is_ok() {
            return Err(JoinError::Revoked);
        }
        if list.members.binary_search(&member.to_owned()).is_ok() {
            return Err(JoinError::AlreadyMember);
        }
        if list.members.len() >= MAX_MEMBERS {
            return Err(JoinError::Full);
        }
        state.invites.remove(at);
        let mut next = state.current.clone();
        next.members.push(member.to_owned());
        next.members.sort();
        next.epoch += 1;
        state.current = next;
        Ok(sign(&self.key, &state.current))
    }

    /// Remove a machine for good and publish the new list.
    pub fn revoke(&self, member: &str) -> Result<Signed, RevokeError> {
        if !valid_id(member) {
            return Err(RevokeError::InvalidMember);
        }
        let mut state = self.lock();
        if member == state.current.authority {
            return Err(RevokeError::Authority);
        }
        let mut next = state.current.clone();
        next.members.retain(|m| m != member);
        if next.revoked.binary_search(&member.to_owned()).is_err() {
            if next.revoked.len() >= MAX_REVOKED {
                return Err(RevokeError::Full);
            }
            next.revoked.push(member.to_owned());
            next.revoked.sort();
        }
        next.epoch += 1;
        state.current = next;
        Ok(sign(&self.key, &state.current))
    }

    pub fn members(&self) -> BTreeSet<String> {
        self.lock().current.members.iter().cloned().collect()
    }
}
