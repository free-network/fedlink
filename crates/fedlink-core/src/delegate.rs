//! Messages between a site (`fedlink-site`) and `fedlink-delegate`, which keeps
//! the owner's signing key on the owner's node. JSON in `ApplicationMessage`s.
//!
//! The key is stored per website: a site can only use the key it imported.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Store the owner's secret key (32 bytes, hex) for this site.
    ImportKey { secret: String },
    /// The public key stored for this site, if any.
    PublicKey,
    /// Sign `payload` as the outbox shard state at `version`.
    SignOutbox { version: u64, payload: Vec<u8> },
    /// Keep `value` (at most [`MAX_STORED`] bytes) for this site, replacing
    /// what it stored before; `None` removes it. The portal keeps its sign-in here.
    Store { value: Option<Vec<u8>> },
    /// What this site stored.
    Load,
}

/// Largest value a site can [`Request::Store`].
pub const MAX_STORED: usize = 16 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// Base58 public key, or none stored.
    Key {
        public: Option<String>,
    },
    /// The signed shard state.
    Signed {
        state: Vec<u8>,
    },
    /// What the site stored (after a `Load` or `Store`).
    Value {
        value: Option<Vec<u8>>,
    },
    Error {
        message: String,
    },
}
