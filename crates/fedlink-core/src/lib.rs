//! What a Freenet site and its fedlink bridge exchange.
//!
//! Two append-only logs, each stored as a `signed-shard-contract` instance
//! (freenet-shared) and so each with exactly one writer:
//!
//! * [`OUTBOX`], signed by the site owner: posts and commands for the bridge.
//! * [`inbox_name`], signed by the bridge, one per bridged account: what the
//!   fediverse sent back.
//!
//! A shard's key follows from its writer's public key and name, so knowing the
//! public keys (and the account name) is enough to find the logs.
//!
//! Payload: the log as JSON. Every write replaces the whole log with
//! `version + 1`; the contract keeps the highest version.

pub mod brand;
pub mod portal;

use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::{ContractKey, Parameters};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use signed_shard_contract::{ShardParams, ShardState};

/// Shard name of the owner's log.
pub const OUTBOX: &str = "fedlink/outbox";
/// Prefix of the bridge's per-account inbox shards.
pub const INBOX_PREFIX: &str = "fedlink/inbox/";

/// Longest account name: shard names are at most 64 bytes.
pub const MAX_ACCOUNT_LEN: usize = 64 - INBOX_PREFIX.len();

/// Shard name of the inbox of bridged account `account`.
pub fn inbox_name(account: &str) -> String {
    format!("{INBOX_PREFIX}{account}")
}

/// Account names: 1..=30 of `a-z 0-9 _` (what fediverse software accepts everywhere).
pub fn valid_account(name: &str) -> bool {
    (1..=30).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Subdomains the bridge keeps for itself (`admin`: the admin interface).
pub const RESERVED_SUBDOMAINS: &[&str] = &["admin"];

/// Whether `name` is kept for the bridge and cannot be anyone's subdomain.
pub fn reserved_subdomain(name: &str) -> bool {
    RESERVED_SUBDOMAINS.contains(&name)
}

/// Base58 code hash of freenet-shared's committed `signed_shard_contract.wasm`.
/// Pinned so browsers can derive keys without carrying the wasm; a test checks it.
pub const SHARD_CODE_HASH: &str = "8ZyomK9qgCFGavjjT45q9oCvb7NVstpQPdKWvFKvMvyv";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("shard: {0}")]
    Shard(String),
    #[error("log payload: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid public key: {0}")]
    Key(String),
}

/// One log entry. `id` is unique within its log; `at` is unix seconds.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry<T> {
    pub id: String,
    pub at: u64,
    #[serde(flatten)]
    pub item: T,
}

/// An append-only log, oldest entry first.
///
/// Reading skips entries this version cannot read (a `type` added later, a
/// damaged entry) instead of failing the whole log: older readers keep
/// working when writers learn new kinds of entries. Appending to a log read
/// this way drops what was skipped: a log's writers should know its kinds.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Log<T> {
    pub entries: Vec<Entry<T>>,
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Log<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            entries: Vec<serde_json::Value>,
        }
        let raw = Raw::deserialize(d)?;
        Ok(Log {
            entries: raw
                .entries
                .into_iter()
                .filter_map(|e| serde_json::from_value(e).ok())
                .collect(),
        })
    }
}

impl<T> Default for Log<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<T> Log<T> {
    pub fn contains(&self, id: &str) -> bool {
        self.entries.iter().any(|e| e.id == id)
    }
}

/// What the owner writes to [`OUTBOX`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// A post written on Freenet (level 2: published from inside the site).
    Post {
        /// HTML.
        content: String,
        /// ActivityPub id of the post this replies to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        in_reply_to: Option<String>,
    },
    /// Follow a remote account: `user@host` or an actor URL.
    Follow {
        actor: String,
    },
    Unfollow {
        actor: String,
    },
    /// Retract a post: the id of a `Post` entry or of a site feed entry.
    Delete {
        post: String,
    },
    /// Like a remote post, by its ActivityPub id (an inbox note's `object`).
    Like {
        object: String,
    },
    /// Take a [`Command::Like`] back.
    Unlike {
        object: String,
    },
}

/// What the bridge writes to an account's inbox. The bridge removes entries
/// again when the fediverse retracts them (Delete, Undo).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Inbound {
    /// A reply to one of our posts, or a post by an account we follow.
    Note {
        /// ActivityPub id of the note.
        object: String,
        actor: Actor,
        /// HTML, sanitized by the bridge.
        content: String,
        /// Our post this replies to (fedlink post id), if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        /// Human-readable link to the note.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        /// ActivityPub id of the post this answers, when that is not ours
        /// (a followed account replying to someone).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        in_reply_to: Option<String>,
        /// Marked sensitive by its author: show it behind `summary`.
        #[serde(default, skip_serializing_if = "is_false")]
        sensitive: bool,
        /// The content warning: text without tags, HTML-escaped like `content`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// Images and other media, by URL on the author's server.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Attachment>,
        /// When its author published it (unix seconds); the entry's `at` is
        /// when the bridge got it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        published: Option<u64>,
    },
    Like {
        actor: Actor,
        post: String,
    },
    Boost {
        actor: Actor,
        post: String,
    },
    Followed {
        actor: Actor,
    },
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A remote account as shown to readers.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Actor {
    /// ActivityPub id.
    pub id: String,
    /// `@user@host`.
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Its avatar's URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Its profile page, for people (the `id` is for servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A media file of a note, on its author's server.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Attachment {
    pub url: String,
    /// MIME type, when the server gave one (`image/png`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// Alt text, as plain text (escape it before showing it as HTML).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Id of a contract whose state is a copy of the picture (perhaps
    /// smaller), for apps that cannot load `url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<String>,
}

/// Parameters of shard `name` written by `writer`.
pub fn params(writer: &VerifyingKey, name: &str) -> Vec<u8> {
    let mut p = writer.as_bytes().to_vec();
    p.extend_from_slice(name.as_bytes());
    p
}

/// Contract key of shard `name` written by `writer`.
pub fn contract_key(writer: &VerifyingKey, name: &str) -> ContractKey {
    ContractKey::from_params(SHARD_CODE_HASH, Parameters::from(params(writer, name)))
        .expect("SHARD_CODE_HASH is valid base58")
}

pub fn parse_key(base58: &str) -> Result<VerifyingKey, Error> {
    let bytes: [u8; 32] = bs58::decode(base58.trim())
        .into_vec()
        .map_err(|e| Error::Key(e.to_string()))?
        .try_into()
        .map_err(|_| Error::Key("expected 32 bytes".into()))?;
    VerifyingKey::from_bytes(&bytes).map_err(|e| Error::Key(e.to_string()))
}

pub fn key_to_string(key: &VerifyingKey) -> String {
    bs58::encode(key.as_bytes()).into_string()
}

/// Verify a shard state fetched from the network and decode its log.
/// An empty state (shard never written) is version 0 with an empty log.
pub fn read<T: DeserializeOwned>(
    state: &[u8],
    writer: &VerifyingKey,
    name: &str,
) -> Result<(u64, Log<T>), Error> {
    if state.is_empty() {
        return Ok((0, Log::default()));
    }
    let params = params(writer, name);
    let shard = ShardParams::parse(&params).map_err(|e| Error::Shard(e.to_string()))?;
    let parsed = ShardState::parse(state).map_err(|e| Error::Shard(e.to_string()))?;
    parsed
        .verify(&params, &shard.publisher)
        .map_err(|e| Error::Shard(e.to_string()))?;
    Ok((parsed.version, serde_json::from_slice(parsed.payload)?))
}

#[cfg(feature = "publisher")]
mod publisher {
    use super::*;
    use ed25519_dalek::SigningKey;

    /// Sign `log` as the state of shard `name` at `version`.
    pub fn write<T: Serialize>(
        log: &Log<T>,
        key: &SigningKey,
        name: &str,
        version: u64,
    ) -> Result<Vec<u8>, Error> {
        let payload = serde_json::to_vec(log)?;
        signed_shard_contract::sign_state(key, name, version, &payload)
            .map_err(|e| Error::Shard(e.to_string()))
    }

    /// The shard contract's wasm, for PUTting a shard that does not exist yet.
    pub use signed_shard_contract::CONTRACT_WASM;
}

#[cfg(feature = "publisher")]
pub use publisher::*;

#[cfg(feature = "node")]
pub mod node;

pub mod admin;
pub mod delegate;

#[cfg(test)]
mod tests {
    #[test]
    fn admin_is_reserved() {
        assert!(super::reserved_subdomain("admin"));
        assert!(!super::reserved_subdomain("ada"));
    }

    use super::*;
    use ed25519_dalek::SigningKey;
    use freenet_stdlib::prelude::ContractCode;

    #[test]
    fn pinned_code_hash_matches_the_wasm() {
        let code = ContractCode::from(signed_shard_contract::CONTRACT_WASM);
        assert_eq!(code.hash().encode(), SHARD_CODE_HASH);
        let key = SigningKey::from_bytes(&[7; 32]);
        assert_eq!(
            contract_key(&key.verifying_key(), OUTBOX),
            signed_shard_contract::contract_key(&params(&key.verifying_key(), OUTBOX)),
        );
    }

    #[test]
    fn roundtrip_and_reject_wrong_writer() {
        let owner = SigningKey::from_bytes(&[1; 32]);
        let other = SigningKey::from_bytes(&[2; 32]);
        let log = Log {
            entries: vec![Entry {
                id: "a".into(),
                at: 1,
                item: Command::Follow {
                    actor: "x@y".into(),
                },
            }],
        };
        let payload = serde_json::to_vec(&log).unwrap();
        let state = signed_shard_contract::sign_state(&owner, OUTBOX, 3, &payload).unwrap();

        let (version, back) = read::<Command>(&state, &owner.verifying_key(), OUTBOX).unwrap();
        assert_eq!((version, back), (3, log));
        assert!(read::<Command>(&state, &other.verifying_key(), OUTBOX).is_err());
        // Bound to the shard name too.
        assert!(read::<Command>(&state, &owner.verifying_key(), &inbox_name("a")).is_err());
        assert_eq!(
            read::<Command>(&[], &owner.verifying_key(), OUTBOX)
                .unwrap()
                .0,
            0
        );
    }

    #[test]
    fn unknown_entries_are_skipped() {
        // A writer newer than this reader: its new kind is left out, the rest read.
        let json = r#"{"entries":[
            {"id":"1","at":1,"type":"follow","actor":"a@b"},
            {"id":"2","at":2,"type":"something_new","x":1},
            {"id":"3","at":3,"type":"like","object":"https://r.example/n/1"}
        ]}"#;
        let log: Log<Command> = serde_json::from_str(json).unwrap();
        assert_eq!(
            log.entries
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "3"]
        );
        assert_eq!(
            log.entries[1].item,
            Command::Like {
                object: "https://r.example/n/1".into()
            }
        );
        // Not a log at all is still an error.
        assert!(serde_json::from_str::<Log<Command>>(r#"{"x":1}"#).is_err());
    }

    #[test]
    fn notes_old_and_new() {
        // What bridges wrote before the media fields: still read, written the same.
        let old = r#"{"type":"note","object":"https://r/n","actor":{"id":"https://r/a","handle":"@a@r"},"content":"<p>hi</p>"}"#;
        let note: Inbound = serde_json::from_str(old).unwrap();
        assert_eq!(serde_json::to_string(&note).unwrap(), old);
        let new = Inbound::Note {
            object: "https://r/n".into(),
            actor: Actor {
                id: "https://r/a".into(),
                handle: "@a@r".into(),
                name: None,
                avatar: Some("https://r/a.png".into()),
                url: Some("https://r/@a".into()),
            },
            content: "<p>hi</p>".into(),
            reply_to: None,
            url: None,
            in_reply_to: Some("https://s/n".into()),
            sensitive: true,
            summary: Some("cw".into()),
            attachments: vec![Attachment {
                url: "https://r/m.png".into(),
                media_type: Some("image/png".into()),
                description: None,
                contract: Some("9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm".into()),
            }],
            published: Some(1_700_000_000),
        };
        let json = serde_json::to_string(&new).unwrap();
        assert!(json.contains(r#""sensitive":true"#), "{json}");
        assert_eq!(serde_json::from_str::<Inbound>(&json).unwrap(), new);
    }

    #[test]
    fn wire_format() {
        let e = Entry {
            id: "1".into(),
            at: 2,
            item: Command::Post {
                content: "<p>hi</p>".into(),
                in_reply_to: None,
            },
        };
        assert_eq!(
            serde_json::to_string(&e).unwrap(),
            r#"{"id":"1","at":2,"type":"post","content":"<p>hi</p>"}"#
        );
    }
}
