//! Messages between a site (`fedlink-site`) and `fedlink-delegate`, which keeps
//! the owner's signing key on the owner's node. JSON in `ApplicationMessage`s.
//!
//! The key is stored per website: a site can only use the key it imported.
//!
//! Upgrades: a new delegate build has a new address and an empty store. The
//! page carries its site's secrets over from older builds still registered on
//! the node ([`LINEAGE`]): [`Request::Export`] to the old one,
//! [`Request::Import`] into the new one (freenet-migrate's format and markers).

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
    /// This site's secrets, for the next delegate build (freenet-migrate
    /// `ExportedSecrets`, CBOR).
    Export,
    /// Secrets an older build (`predecessor`, its base58 code hash) exported
    /// for this site. Never clobbers; runs once per predecessor.
    Import { predecessor: String, data: Vec<u8> },
    /// Whether this site already imported data from `predecessor`.
    Migrated { predecessor: String },
}

/// Earlier delegate builds, newest first: `<base58 code hash> <export|legacy>`
/// per line. `legacy` builds predate [`Request::Export`]: only the value a
/// site stored ([`Request::Load`]) can be carried over from them.
pub const LINEAGE: &str = include_str!("../delegate-lineage.txt");

/// One earlier delegate build.
pub struct Predecessor<'a> {
    pub code_hash: &'a str,
    /// Answers [`Request::Export`].
    pub exports: bool,
}

/// [`LINEAGE`], newest first.
pub fn predecessors() -> Vec<Predecessor<'static>> {
    LINEAGE
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let (code_hash, kind) = l.split_once(' ')?;
            Some(Predecessor {
                code_hash,
                exports: kind.trim() == "export",
            })
        })
        .collect()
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
    /// [`Request::Export`]: freenet-migrate `ExportedSecrets`, CBOR.
    Exported {
        data: Vec<u8>,
    },
    /// [`Request::Import`] or [`Request::Migrated`]: whether this predecessor
    /// is done for the site, and how many secrets came over now.
    Migration {
        done: bool,
        imported: usize,
    },
    Error {
        message: String,
    },
}

#[cfg(test)]
mod tests {
    #[test]
    fn lineage_names_code_hashes() {
        let p = super::predecessors();
        assert!(!p.is_empty());
        for p in p {
            let bytes = bs58::decode(p.code_hash).into_vec().unwrap();
            assert_eq!(bytes.len(), 32, "{}", p.code_hash);
        }
    }
}
