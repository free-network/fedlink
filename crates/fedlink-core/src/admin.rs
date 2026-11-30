//! The bridge's admin API, shared by the bridge and its admin UI.
//!
//! `GET /api/status` → [`Status`]; `POST /api/sources` and
//! `PUT /api/sources/{name}` take a [`SourceConfig`]; `DELETE /api/sources/{name}`;
//! `POST /api/sync` runs a sync now. Errors are plain-text bodies.

use serde::{Deserialize, Serialize};

/// What the admin sets for one bridged account.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct SourceConfig {
    /// Account name: `@name@bridge-domain`. Fixed once created.
    pub name: String,
    pub display_name: Option<String>,
    /// Profile text (HTML).
    pub summary: Option<String>,
    /// Instance id (base58) of the Freenet website whose feed is published.
    pub site: Option<String>,
    /// Path of the RSS/Atom/JSON feed inside the website, e.g. `feed.xml`.
    pub feed_path: Option<String>,
    /// Owner public key (base58): their outbox is read for posts and commands.
    pub owner_key: Option<String>,
    pub enabled: bool,
}

impl SourceConfig {
    /// Why this config cannot be saved, if it cannot.
    pub fn problem(&self) -> Option<String> {
        if !crate::valid_account(&self.name) {
            return Some("name must be 1-30 characters of a-z, 0-9 and _".into());
        }
        if self.site.is_none() && self.owner_key.is_none() {
            return Some("set a site, an owner key, or both".into());
        }
        if let Some(site) = &self.site {
            let ok = bs58::decode(site).into_vec().is_ok_and(|b| b.len() == 32);
            if !ok {
                return Some("site must be a contract instance id (base58)".into());
            }
            if self.feed_path.as_deref().is_none_or(str::is_empty) {
                return Some("a site needs the path of its feed".into());
            }
        }
        if let Some(key) = &self.owner_key
            && crate::parse_key(key).is_err()
        {
            return Some("owner key must be a base58 ed25519 public key".into());
        }
        None
    }
}

/// A source as the bridge sees it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SourceStatus {
    pub config: SourceConfig,
    /// `@name@domain`.
    pub handle: String,
    /// Instance id of this account's inbox shard, for the site widget.
    pub inbox_id: String,
    /// Unix seconds of the last finished sync.
    pub last_sync: Option<i64>,
    pub last_error: Option<String>,
    pub followers: i64,
    pub following: i64,
    pub posts: i64,
    pub inbox: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Status {
    pub domain: String,
    /// The key the bridge signs inbox shards with (base58).
    pub bridge_key: String,
    pub sources: Vec<SourceStatus>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation() {
        let mut c = SourceConfig {
            name: "blog".into(),
            ..Default::default()
        };
        assert!(c.problem().is_some(), "needs a site or owner key");
        c.site = Some(bs58::encode([1u8; 32]).into_string());
        assert!(c.problem().is_some(), "site needs a feed path");
        c.feed_path = Some("feed.xml".into());
        assert_eq!(c.problem(), None);
        c.name = "Blog".into();
        assert!(c.problem().is_some());
    }
}
