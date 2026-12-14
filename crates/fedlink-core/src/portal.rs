//! The portal: a Freenet page where people sign in with Viso and ask the
//! bridge for accounts. One per bridge.
//!
//! * The **meta contract** (`fedlink-meta-contract`) is found through the
//!   bridge's freenet-migrate pointer ([`META_APP_ID`]), so its code can be
//!   upgraded. Parameters: [`meta_params`]. State: [`MetaState`]: the
//!   bridge's [`Config`], signed by it, and the [`Registration`]s of
//!   signed-in personas, each checked by the contract.
//! * A registered app key writes its requests to its own shard
//!   [`REQUESTS`]; the bridge answers in [`responses_name`]. Both logs hold
//!   [`Sealed`] entries, encrypted between the app key and the bridge key
//!   (X25519 of the two ed25519 keys). Every app key of a persona gets the
//!   same answers: an [`Answer`] per request of any of them (entry id = the
//!   request's), plus the persona's state split into entries
//!   ([`SUBDOMAIN`], [`DEVICES`], [`account_entry`]). The bridge rewrites a
//!   shard only when an entry changed, and keeps unchanged entries as they
//!   were. So signing in again shows the same subdomain, accounts and requests.
//!
//! Credentials are opaque here: `viso-auth` (AGPL) parses and checks them in
//! the contract, the bridge and the portal. Apps other than the portal page
//! (Radica) register a key of their own with [`portal_app_path`],
//! [`connect_message`], [`bare_credential`] and [`registration_delta`].
//!
//! What a device does with an account (posts, follows, replies, likes) goes
//! to its outbox for that account ([`portal_outbox_name`]), not to the
//! requests: the bridge reads it for accounts the device's persona owns,
//! made in the portal or claimed. A claimed account posts from its contract,
//! so there it takes replies (posts with `in_reply_to`), likes and follows.

use crypto_box::aead::{Aead, generic_array::GenericArray};
use crypto_box::{ChaChaBox, PublicKey, SecretKey};
use ed25519_dalek::{Signature, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// freenet-migrate pointer app id of a bridge's meta contract.
pub const META_APP_ID: &[u8] = b"fedlink.meta";
/// Shard of an app key's requests, signed by the app key.
pub const REQUESTS: &str = "fedlink/requests";

/// Shard of what a device writes for account `account` (stored name,
/// `user.sub`, [`OwnedAccount::name`]), signed by its app key: an outbox
/// (`Log<Command>`) like an owner's. Read for an account made with a portal
/// source (posts and everything else) and for a claimed account (replies,
/// likes, follows), as long as the device's persona owns it.
pub fn portal_outbox_name(account: &str) -> String {
    format!("fedlink/outbox/{account}")
}
/// Response entries of the persona's state, one per part so a change
/// rewrites only its part: the subdomain (`Option<String>`), the devices
/// (`Vec<Device>`), and one per account ([`account_entry`], an [`OwnedAccount`]).
pub const SUBDOMAIN: &str = "subdomain";
pub const DEVICES: &str = "devices";
/// The persona's ban: the reason, or null when not banned.
pub const BAN: &str = "ban";
pub const ACCOUNT_PREFIX: &str = "account:";

pub fn account_entry(name: &str) -> String {
    format!("{ACCOUNT_PREFIX}{name}")
}
/// Domain tags of the signatures in the meta contract.
const CONFIG_DOMAIN: &[u8] = b"fedlink-meta/config-v1";
const REGISTER_DOMAIN: &[u8] = b"fedlink-meta/register-v1";

/// The bridge's pointer to its current meta contract code.
pub fn meta_pointer_id(bridge: &VerifyingKey) -> freenet_stdlib::prelude::ContractInstanceId {
    freenet_migrate::pointer::pointer_contract_id(bridge, META_APP_ID)
        .expect("META_APP_ID is a valid app id")
}

/// The pointer contract's parameters for a bridge.
pub fn meta_pointer_params(bridge: &VerifyingKey) -> Vec<u8> {
    freenet_migrate::pointer::pointer_params(bridge, META_APP_ID)
        .expect("META_APP_ID is a valid app id")
}

/// A pointer record naming `code_hash` as the current meta contract code,
/// signed by the bridge (freenet-migrate's wire format).
pub fn meta_pointer_state(bridge: &SigningKey, version: u32, code_hash: [u8; 32]) -> Vec<u8> {
    use ed25519_dalek::Signer;
    use freenet_migrate::pointer::{PointerRecord, pointer_signing_message};
    let params = meta_pointer_params(&bridge.verifying_key());
    let signature = bridge
        .sign(&pointer_signing_message(&params, version, &code_hash))
        .to_bytes();
    PointerRecord {
        version,
        code_hash,
        signature,
    }
    .encode()
    .to_vec()
}

/// Base58 code hash of freenet-shared's web container contract, the
/// portal's (`fedlink-bridge/web-container-contract.wasm`, fixed for good).
pub const WEB_CONTAINER_CODE_HASH: &str = "9QneSJ2y5cufcTmBkKXLsh8uDNLY6yUWDEQ7vfCmVG1H";
/// Suffix of the portal's web container parameters, after the bridge key.
pub const WEB_SALT: &[u8] = b"fedlink-portal";

/// The portal's web container parameters.
pub fn portal_params(bridge: &VerifyingKey) -> Vec<u8> {
    let mut p = bridge.to_bytes().to_vec();
    p.extend_from_slice(WEB_SALT);
    p
}

/// The portal's app path, `/v1/contract/web/<id>/`: what sign-in
/// certificates are bound to, and the second half of [`meta_params`].
pub fn portal_app_path(bridge: &VerifyingKey) -> String {
    let key = freenet_stdlib::prelude::ContractKey::from_params(
        WEB_CONTAINER_CODE_HASH,
        freenet_stdlib::prelude::Parameters::from(portal_params(bridge)),
    )
    .expect("WEB_CONTAINER_CODE_HASH is valid base58");
    format!("/v1/contract/web/{}/", key.id())
}

/// The challenge a sign-in certificate names an app key with:
/// `wd1.<app key hex>.<nonce>` (Viso's connect format, whoiam-delegation).
pub fn connect_challenge(app_key: &VerifyingKey, nonce: &str) -> String {
    format!("wd1.{}.{nonce}", hex(app_key.as_bytes()))
}

/// What a persona signs (ed25519, signature as hex) to certify an app key
/// for the app at `base`: whoiam-delegation's `whoiam-connect-v1` message.
/// `base` is the page's URL, origin and path; its path must be the
/// portal's ([`portal_app_path`]), e.g. `http://127.0.0.1:7509/v1/contract/web/<id>/`.
/// `ts`: unix milliseconds.
pub fn connect_message(persona: &[u8; 32], base: &str, challenge: &str, ts: u64) -> Vec<u8> {
    let mut m = b"whoiam-connect-v1".to_vec();
    m.extend_from_slice(persona);
    for f in [base, challenge] {
        m.extend_from_slice(&(f.len() as u32).to_le_bytes());
        m.extend_from_slice(f.as_bytes());
    }
    m.extend_from_slice(&ts.to_le_bytes());
    m
}

/// A [`Registration::credential`] without a badge: the persona and its
/// signature over [`connect_message`]. Enough for anything but a subdomain,
/// claiming the persona's own author account included.
pub fn bare_credential(
    persona: &[u8; 32],
    base: &str,
    challenge: &str,
    ts: u64,
    sig_hex: &str,
) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "persona": persona,
        "cert": { "base": base, "challenge": challenge, "ts": ts, "sig": sig_hex },
    }))
    .expect("serializes")
}

/// The meta contract update that adds `registration` (an UPDATE delta).
pub fn registration_delta(registration: &Registration) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "config": null,
        "registrations": [registration],
    }))
    .expect("serializes")
}

/// The meta contract's key, from the bridge's pointer state (fetched from
/// [`meta_pointer_id`]): the pointer names the current code.
/// `app_path`: the portal's ([`portal_app_path`]) or a client app's whose
/// meta contract the bridge keeps (its `client_apps`).
pub fn meta_key(
    bridge: &VerifyingKey,
    pointer_state: &[u8],
    app_path: &str,
) -> Result<freenet_stdlib::prelude::ContractKey, String> {
    use freenet_migrate::pointer::PointerRecord;
    let record = PointerRecord::decode(pointer_state).map_err(|e| e.to_string())?;
    record
        .verify(&meta_pointer_params(bridge), bridge)
        .map_err(|e| e.to_string())?;
    let params = meta_params(bridge, app_path);
    freenet_stdlib::prelude::ContractKey::from_params(
        bs58::encode(record.code_hash).into_string(),
        freenet_stdlib::prelude::Parameters::from(params),
    )
    .map_err(|e| e.to_string())
}

/// An answer in a device's response shard, with its request's id and time.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AnswerEntry {
    pub id: String,
    pub at: u64,
    pub request: Request,
    pub outcome: Outcome,
}

/// What a device's response shard ([`responses_name`]) says, opened with
/// its app key: the persona's state (`None` until the bridge knows the
/// device) and the answers to the persona's requests, oldest first.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Responses {
    pub persona: Option<PersonaState>,
    pub answers: Vec<AnswerEntry>,
}

/// Opens a device's response log. Entries it cannot open are left out.
pub fn read_responses(
    log: &crate::Log<Sealed>,
    app: &SigningKey,
    bridge: &VerifyingKey,
) -> Responses {
    let mut r = Responses::default();
    for e in &log.entries {
        let Ok(v) = e.item.open::<serde_json::Value>(app, bridge) else {
            continue;
        };
        let persona = || PersonaState::default();
        if e.id == SUBDOMAIN {
            r.persona.get_or_insert_with(persona).subdomain =
                serde_json::from_value(v).ok().flatten();
        } else if e.id == DEVICES {
            r.persona.get_or_insert_with(persona).devices =
                serde_json::from_value(v).unwrap_or_default();
        } else if e.id == BAN {
            r.persona.get_or_insert_with(persona).banned = serde_json::from_value(v).ok().flatten();
        } else if e.id.starts_with(ACCOUNT_PREFIX) {
            if let Ok(a) = serde_json::from_value(v) {
                r.persona.get_or_insert_with(persona).accounts.push(a);
            }
        } else if let Ok(a) = serde_json::from_value::<Answer>(v) {
            r.answers.push(AnswerEntry {
                id: e.id.clone(),
                at: e.at,
                request: a.request,
                outcome: a.outcome,
            });
        }
    }
    r.answers.sort_by_key(|a| a.at);
    r
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Shard of the bridge's answers to one app key.
pub fn responses_name(app_key: &VerifyingKey) -> String {
    format!("fedlink/responses/{}", crate::key_to_string(app_key))
}

/// Meta contract parameters: the bridge key, then the portal's app path
/// (`/v1/contract/web/<id>/`) that sign-in certificates are bound to.
pub fn meta_params(bridge: &VerifyingKey, app_path: &str) -> Vec<u8> {
    let mut p = bridge.to_bytes().to_vec();
    p.extend_from_slice(app_path.as_bytes());
    p
}

pub fn parse_meta_params(p: &[u8]) -> Result<(VerifyingKey, &str), String> {
    if p.len() < 32 {
        return Err("meta parameters are too short".into());
    }
    let (key, path) = p.split_at(32);
    let key =
        VerifyingKey::from_bytes(key.try_into().expect("32 bytes")).map_err(|e| e.to_string())?;
    Ok((key, std::str::from_utf8(path).map_err(|e| e.to_string())?))
}

/// What the bridge tells the portal.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Config {
    /// Raised on every change; the highest wins.
    pub version: u64,
    pub domain: String,
    /// Account requests wait for the admin.
    pub approvals: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SignedConfig {
    pub config: Config,
    pub signature: Signature,
}

/// A persona's app key, admitted by its Viso sign-in (and badge, if any).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Registration {
    /// `fedlink_meta_contract::AnyCredential` as JSON: persona, sign-in
    /// certificate naming the app key, and a badge if the persona has one.
    pub credential: Vec<u8>,
    /// The app key's signature over [`register_message`] (and the counter,
    /// when not 0).
    pub signature: Signature,
    /// Raised to send the registration again: the meta contract keeps the
    /// highest, so a resend is a change every node passes on (the same one
    /// again would stop at the first node that has it).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub counter: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MetaState {
    pub config: SignedConfig,
    pub registrations: Vec<Registration>,
}

fn config_message(params: &[u8], c: &Config) -> Vec<u8> {
    let mut m = CONFIG_DOMAIN.to_vec();
    m.extend_from_slice(params);
    m.extend_from_slice(&serde_json::to_vec(c).expect("config serializes"));
    m
}

/// What an app key signs to register with the meta contract of `params`.
pub fn register_message(params: &[u8]) -> Vec<u8> {
    let mut m = REGISTER_DOMAIN.to_vec();
    m.extend_from_slice(params);
    m
}

impl SignedConfig {
    pub fn sign(config: Config, bridge: &SigningKey, params: &[u8]) -> Self {
        use ed25519_dalek::Signer;
        let signature = bridge.sign(&config_message(params, &config));
        SignedConfig { config, signature }
    }

    pub fn verify(&self, bridge: &VerifyingKey, params: &[u8]) -> Result<(), String> {
        bridge
            .verify_strict(&config_message(params, &self.config), &self.signature)
            .map_err(|_| "bad config signature".into())
    }
}

impl Registration {
    pub fn new(credential: Vec<u8>, app: &SigningKey, params: &[u8]) -> Self {
        Self::with_counter(credential, app, params, 0)
    }

    pub fn with_counter(
        credential: Vec<u8>,
        app: &SigningKey,
        params: &[u8],
        counter: u64,
    ) -> Self {
        use ed25519_dalek::Signer;
        Registration {
            credential,
            signature: app.sign(&Self::message(params, counter)),
            counter,
        }
    }

    /// Without a counter: what registrations made before it signed.
    fn message(params: &[u8], counter: u64) -> Vec<u8> {
        let mut m = register_message(params);
        if counter != 0 {
            m.extend_from_slice(&counter.to_be_bytes());
        }
        m
    }

    /// Checks the signature; the credential (which names `app_key`) is the caller's.
    pub fn verify(&self, app_key: &VerifyingKey, params: &[u8]) -> Result<(), String> {
        app_key
            .verify(&Self::message(params, self.counter), &self.signature)
            .map_err(|_| "bad registration signature".into())
    }
}

/// What an account posts: a website's feed and/or an owner outbox, a
/// single-author contract to extract (a feed, a profile, a website; the
/// multi-user ones are the admin's), or posts written in the portal. Set
/// when the account is made, fixed from then on.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct SourceSpec {
    pub site: Option<String>,
    pub feed_path: Option<String>,
    pub owner_key: Option<String>,
    pub contract: Option<String>,
    /// Posts written in the portal by the persona's devices.
    #[serde(default)]
    pub portal: bool,
}

impl SourceSpec {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Plain text as HTML text: `&`, `<`, `>` escaped.
pub fn escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// What a signed-in persona asks the bridge. Accounts the persona owns live
/// on its subdomain: `@name@sub.domain`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Take a subdomain (once; `a-z 0-9 _`).
    ClaimSubdomain {
        name: String,
    },
    /// A new account on the persona's subdomain, with what it posts: tested
    /// by the bridge before the account is made, and fixed from then on
    /// (deleting the account is the only way to change it).
    CreateAccount {
        name: String,
        display_name: Option<String>,
        summary: Option<String>,
        sources: SourceSpec,
    },
    /// An account the persona owns or claimed, by handle.
    UpdateProfile {
        handle: String,
        display_name: Option<String>,
        summary: Option<String>,
        enabled: bool,
    },
    DeleteAccount {
        handle: String,
    },
    /// Names the sending device (shown in the device list).
    NameDevice {
        name: String,
    },
    /// Stops a device of the persona (by app key, base58): its requests and
    /// its posts are ignored from then on. May be the sending device.
    UnlinkDevice {
        app_key: String,
    },
    /// Asks the admin to look again at a request automatic moderation
    /// declined (`request`: its id), with the persona's reasons.
    Appeal {
        request: String,
        text: String,
    },
    /// Take over the account the bridge made for an author of an extracted
    /// contract. Done at once when the author key is the persona's own, else
    /// once a proof text the bridge hands out is posted from that account.
    ClaimAuthor {
        handle: String,
    },
    /// Take over every account the bridge made for an author whose key is
    /// the persona's own (a mirrored Radica persona), without knowing its
    /// handle: `Done` with the handles, or `Rejected` when there is none
    /// (not mirrored yet). Bridges before this answer `Failed` (unreadable).
    ClaimOwnAuthor,
    /// The accounts an account the persona owns or claimed also is
    /// (`alsoKnownAs`): `user@host` or actor URLs, resolved by the bridge; an
    /// account named here may move its followers to this one. Replaces the
    /// list; empty clears it. `Done` with the actor ids. Bridges before this
    /// answer `Failed` (unreadable).
    SetAliases {
        handle: String,
        aliases: Vec<String>,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    /// Waiting for the admin.
    Pending,
    /// A claim waiting for its proof: `text` posted from the claimed account.
    /// The bridge looks for it every few minutes.
    AwaitingProof {
        text: String,
    },
    /// Declined by automatic moderation: final unless appealed ([`Request::Appeal`]).
    Moderated {
        reason: String,
    },
    /// Waiting for the admin, who sees why: moderation's `reason` and the
    /// persona's `appeal`. `by_system`: moderation reached no verdict, so the
    /// bridge appealed by itself.
    Appealed {
        reason: String,
        appeal: String,
        #[serde(default)]
        by_system: bool,
    },
    Done {
        detail: String,
    },
    Rejected {
        reason: String,
    },
    Failed {
        error: String,
    },
}

impl Outcome {
    /// Whether the request is finished.
    pub fn is_final(&self) -> bool {
        !matches!(
            self,
            Outcome::Pending | Outcome::AwaitingProof { .. } | Outcome::Appealed { .. }
        )
    }
}

/// A request of the persona (from any of its app keys) and what became of it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Answer {
    pub request: Request,
    pub outcome: Outcome,
}

/// The persona as the bridge sees it, put together from the
/// [`SUBDOMAIN`], [`DEVICES`] and [`account_entry`] response entries.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct PersonaState {
    pub subdomain: Option<String>,
    pub accounts: Vec<OwnedAccount>,
    /// The persona's linked devices (app keys).
    #[serde(default)]
    pub devices: Vec<Device>,
    /// Banned by the admin, and why: requests are refused and accounts are off.
    #[serde(default)]
    pub banned: Option<String>,
}

/// A signed-in device of a persona.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Device {
    /// Its app key (base58).
    pub app_key: String,
    pub name: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OwnedAccount {
    pub handle: String,
    /// The account's stored name (`user.sub`): its portal outbox shard's name.
    #[serde(default)]
    pub name: String,
    pub display_name: Option<String>,
    pub summary: Option<String>,
    pub site: Option<String>,
    pub feed_path: Option<String>,
    pub owner_key: Option<String>,
    /// A single-author contract this account extracts, and its kind.
    #[serde(default)]
    pub contract: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    /// Posts written in the portal.
    #[serde(default)]
    pub portal: bool,
    pub enabled: bool,
    /// Claimed from an extracted contract: its posts come from there; its
    /// devices' outboxes add replies, likes and follows.
    pub claimed: bool,
    pub posts: i64,
    pub followers: i64,
    /// Whom the account follows (asked for, and accepted or not yet).
    #[serde(default)]
    pub following: Vec<Following>,
    /// Actor ids the account also is ([`Request::SetAliases`]).
    #[serde(default)]
    pub also_known_as: Vec<String>,
    /// What went wrong when the bridge last read the account's sources and
    /// outboxes (a follow it could not resolve, a limit reached), if anything.
    #[serde(default)]
    pub error: Option<String>,
}

/// A remote account an account follows.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Following {
    /// ActivityPub id.
    pub actor: String,
    /// `@user@host`, once the bridge fetched the account.
    pub handle: Option<String>,
    /// The remote server accepted the follow: its posts come in.
    pub accepted: bool,
}

/// One encrypted log entry: XChaCha20-Poly1305 under the X25519 key the two
/// parties share.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Sealed {
    pub nonce: [u8; 24],
    pub data: Vec<u8>,
}

fn shared(mine: &SigningKey, theirs: &VerifyingKey) -> ChaChaBox {
    let secret = SecretKey::from(mine.to_scalar_bytes());
    let public = PublicKey::from(theirs.to_montgomery().to_bytes());
    ChaChaBox::new(&public, &secret)
}

impl Sealed {
    /// `nonce` must be random (24 bytes: no birthday worries).
    pub fn seal<T: Serialize>(
        value: &T,
        mine: &SigningKey,
        theirs: &VerifyingKey,
        nonce: [u8; 24],
    ) -> Self {
        let plain = serde_json::to_vec(value).expect("serializes");
        let data = shared(mine, theirs)
            .encrypt(GenericArray::from_slice(&nonce), plain.as_slice())
            .expect("encrypting into memory cannot fail");
        Sealed { nonce, data }
    }

    pub fn open<T: DeserializeOwned>(
        &self,
        mine: &SigningKey,
        theirs: &VerifyingKey,
    ) -> Result<T, String> {
        let plain = shared(mine, theirs)
            .decrypt(GenericArray::from_slice(&self.nonce), self.data.as_slice())
            .map_err(|_| "cannot decrypt (wrong key or damaged)".to_string())?;
        serde_json::from_slice(&plain).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_both_ways() {
        let app = SigningKey::from_bytes(&[1; 32]);
        let bridge = SigningKey::from_bytes(&[2; 32]);
        let req = Request::ClaimSubdomain { name: "ada".into() };
        let s = Sealed::seal(&req, &app, &bridge.verifying_key(), [7; 24]);
        assert_eq!(
            s.open::<Request>(&bridge, &app.verifying_key()).unwrap(),
            req
        );
        let other = SigningKey::from_bytes(&[3; 32]);
        assert!(s.open::<Request>(&other, &app.verifying_key()).is_err());
    }

    #[test]
    fn signatures_are_bound_to_the_meta_contract() {
        let bridge = SigningKey::from_bytes(&[2; 32]);
        let p = meta_params(&bridge.verifying_key(), "/v1/contract/web/X/");
        let (k, path) = parse_meta_params(&p).unwrap();
        assert_eq!((k, path), (bridge.verifying_key(), "/v1/contract/web/X/"));
        let c = Config {
            version: 1,
            domain: "b.example".into(),
            approvals: true,
        };
        let signed = SignedConfig::sign(c, &bridge, &p);
        signed.verify(&bridge.verifying_key(), &p).unwrap();
        let other = meta_params(&bridge.verifying_key(), "/v1/contract/web/Y/");
        assert!(signed.verify(&bridge.verifying_key(), &other).is_err());

        let app = SigningKey::from_bytes(&[1; 32]);
        let r = Registration::new(b"{}".to_vec(), &app, &p);
        r.verify(&app.verifying_key(), &p).unwrap();
        assert!(r.verify(&app.verifying_key(), &other).is_err());
    }

    #[test]
    fn pointer_records_verify() {
        let bridge = SigningKey::from_bytes(&[2; 32]);
        let state = meta_pointer_state(&bridge, 3, [9; 32]);
        let r = freenet_migrate::pointer::PointerRecord::decode(&state).unwrap();
        r.verify(
            &meta_pointer_params(&bridge.verifying_key()),
            &bridge.verifying_key(),
        )
        .unwrap();
        assert_eq!((r.version, r.code_hash), (3, [9; 32]));
    }

    #[test]
    fn responses_open_with_the_app_key() {
        let app = SigningKey::from_bytes(&[1; 32]);
        let bridge = SigningKey::from_bytes(&[2; 32]);
        let seal = |v: serde_json::Value| Sealed::seal(&v, &bridge, &app.verifying_key(), [3; 24]);
        let entry = |id: &str, at, item| crate::Entry {
            id: id.into(),
            at,
            item,
        };
        let account = serde_json::json!({
            "handle": "@ada@radica.b", "name": "ada.radica", "display_name": null, "summary": null,
            "site": null, "feed_path": null, "owner_key": null, "enabled": true, "claimed": true,
            "posts": 3, "followers": 1,
            "following": [{"actor": "https://m/users/x", "handle": "@x@m", "accepted": true}],
        });
        let log = crate::Log {
            entries: vec![
                entry(
                    "r2",
                    9,
                    seal(serde_json::json!({
                        "request": {"op": "claim_author", "handle": "@ada@radica.b"},
                        "outcome": {"status": "done", "detail": "claimed"},
                    })),
                ),
                entry(SUBDOMAIN, 5, seal(serde_json::Value::Null)),
                entry(&account_entry("ada.radica"), 5, seal(account)),
            ],
        };
        let r = read_responses(&log, &app, &bridge.verifying_key());
        let persona = r.persona.unwrap();
        assert_eq!(persona.subdomain, None);
        assert_eq!(
            persona.accounts[0].following[0].handle.as_deref(),
            Some("@x@m")
        );
        assert_eq!(persona.accounts[0].error, None, "older bridges send none");
        assert_eq!(r.answers.len(), 1);
        assert_eq!(r.answers[0].id, "r2");
        assert!(r.answers[0].outcome.is_final());
        // Another key reads nothing.
        let other = SigningKey::from_bytes(&[9; 32]);
        assert_eq!(
            read_responses(&log, &other, &bridge.verifying_key()),
            Responses::default()
        );
    }

    #[test]
    fn meta_keys_follow_the_pointer() {
        let bridge = SigningKey::from_bytes(&[2; 32]);
        let state = meta_pointer_state(&bridge, 1, [9; 32]);
        let portal = portal_app_path(&bridge.verifying_key());
        let key = meta_key(&bridge.verifying_key(), &state, &portal).unwrap();
        assert_eq!(key.encoded_code_hash(), bs58::encode([9; 32]).into_string());
        let radica = meta_key(&bridge.verifying_key(), &state, "/v1/contract/web/R/").unwrap();
        assert_ne!(key.id(), radica.id(), "an instance per app");
        let other = SigningKey::from_bytes(&[3; 32]);
        assert!(
            meta_key(&other.verifying_key(), &state, &portal).is_err(),
            "signed by the bridge"
        );
        assert!(portal_app_path(&bridge.verifying_key()).starts_with("/v1/contract/web/"));
        assert!(connect_challenge(&other.verifying_key(), "n").starts_with("wd1."));
    }

    #[test]
    fn wire_shapes() {
        let r: Request =
            serde_json::from_str(r#"{"op":"claim_author","handle":"@a@room.b"}"#).unwrap();
        assert_eq!(
            r,
            Request::ClaimAuthor {
                handle: "@a@room.b".into()
            }
        );
        assert_eq!(
            serde_json::to_string(&Outcome::Pending).unwrap(),
            r#"{"status":"pending"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::ClaimOwnAuthor).unwrap(),
            r#"{"op":"claim_own_author"}"#
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"op":"claim_own_author"}"#).unwrap(),
            Request::ClaimOwnAuthor
        );
        assert!(responses_name(&SigningKey::from_bytes(&[1; 32]).verifying_key()).len() <= 64);
    }
}
