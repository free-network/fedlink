//! The bridge's admin API, shared by the bridge and its admin UI.
//!
//! `GET /api/status` → [`Status`]; `POST /api/sources` and
//! `PUT /api/sources/{name}` take a [`SourceConfig`]; `DELETE /api/sources/{name}`;
//! `POST /api/sync` runs a sync now. With a portal: `PUT /api/portal/settings`
//! takes [`PortalSettings`], `POST /api/portal/requests/{app_key}/{id}` a
//! [`Decision`]. Errors are plain-text bodies.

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
    /// Instance id (base58) of any Freenet contract whose content is extracted
    /// (clover-extract): a multi-user index (a room, a board, a directory) on
    /// the extractor subdomain `name.domain`, with an account per author,
    /// `@author@name.domain`, and a group `@name@name.domain`. Single-author
    /// contracts are linked by their owners on user subdomains (the portal).
    #[serde(default)]
    pub contract: Option<String>,
    /// Extractor kind for `contract` (one of [`Status::kinds`]); unset: detected.
    #[serde(default)]
    pub kind: Option<String>,
    /// Posts written in the portal by the owning persona's devices
    /// (`portal::portal_outbox_name`). Portal accounts only.
    #[serde(default)]
    pub portal_outbox: bool,
    pub enabled: bool,
}

impl SourceConfig {
    /// Why this config cannot be saved, if it cannot.
    pub fn problem(&self) -> Option<String> {
        if !crate::valid_account(&self.name) {
            return Some("name must be 1-30 characters of a-z, 0-9 and _".into());
        }
        if let Some(contract) = &self.contract {
            if self.site.is_some() || self.owner_key.is_some() {
                return Some(
                    "an extracted contract cannot be combined with a site or owner key".into(),
                );
            }
            if !is_instance_id(contract) {
                return Some("contract must be a contract instance id (base58)".into());
            }
            return None;
        }
        if self.kind.is_some() {
            return Some("a kind needs a contract".into());
        }
        if self.site.is_none() && self.owner_key.is_none() && !self.portal_outbox {
            return Some("set a site, an owner key, both, or a contract".into());
        }
        if let Some(site) = &self.site {
            if !is_instance_id(site) {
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

fn is_instance_id(s: &str) -> bool {
    bs58::decode(s).into_vec().is_ok_and(|b| b.len() == 32)
}

/// An account the bridge made for an extracted contract.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AccountStatus {
    /// `@user@name.domain`.
    pub handle: String,
    pub display_name: Option<String>,
    /// The author as the contract names them; `None` for the group account.
    pub author: Option<String>,
    pub followers: i64,
    pub posts: i64,
    /// Its inbox shard's contract id: replies to its posts, its follows, mentions.
    #[serde(default)]
    pub inbox_id: String,
    /// Stored name (`user.source`), for `/api/accounts/<name>/disable`.
    #[serde(default)]
    pub name: String,
    /// Turned off by the admin (spam): posts nothing, its posts withdrawn.
    #[serde(default)]
    pub disabled: bool,
    /// Actor ids it also is (`alsoKnownAs`), see [`Aliases`].
    #[serde(default)]
    pub also_known_as: Vec<String>,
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
    /// Extractor kind in use for an extracted contract (set or detected).
    #[serde(default)]
    pub kind: Option<String>,
    /// The accounts of an extracted contract, group account first.
    #[serde(default)]
    pub accounts: Vec<AccountStatus>,
    /// Actor ids its account also is (`alsoKnownAs`), see [`Aliases`].
    #[serde(default)]
    pub also_known_as: Vec<String>,
}

/// `PUT /api/accounts/<name>/aliases`: the accounts it also is, as
/// `user@host` or actor URLs; the bridge resolves them to actor ids (the
/// answer) and refuses with 400 when one does not resolve. An account named
/// here may move its followers to this one. Empty clears the list.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Aliases {
    pub aliases: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Status {
    pub domain: String,
    /// The key the bridge signs inbox shards with (base58).
    pub bridge_key: String,
    pub sources: Vec<SourceStatus>,
    /// Extractor kinds a contract can be read as.
    #[serde(default)]
    pub kinds: Vec<String>,
    /// The multi-user ones: bridged on a subdomain, an account per author.
    #[serde(default)]
    pub index_kinds: Vec<String>,
    /// Set when the bridge publishes a portal.
    #[serde(default)]
    pub portal: Option<PortalStatus>,
}

/// The portal where badge holders ask for accounts.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PortalStatus {
    /// The portal page on a local node.
    pub url: String,
    /// Instance id of the meta contract.
    pub meta: String,
    pub settings: PortalSettings,
    /// Whether the bridge has an LLM for [`ApprovalMode::Llm`].
    #[serde(default)]
    pub moderation_available: bool,
    pub personas: Vec<PersonaStatus>,
    /// Requests waiting for a decision, oldest first.
    pub pending: Vec<PendingRequest>,
    /// Requests automatic moderation declined and that were appealed.
    #[serde(default)]
    pub appeals: Vec<PendingRequest>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct PortalSettings {
    /// How new subdomains and accounts are approved.
    pub mode: ApprovalMode,
}

/// Who approves a new subdomain or account.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// The admin, every time.
    #[default]
    Manual,
    /// An LLM checks names and profile text for profanity and inconsiderate
    /// language: what passes is carried out, the rest can be appealed to the admin.
    Llm,
    /// Everything, at once.
    Allow,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PersonaStatus {
    /// Viso persona key (base58).
    pub persona: String,
    pub subdomain: Option<String>,
    /// The badge it signed in with; empty: none (no subdomain then).
    pub proof: String,
    /// Handles of its accounts.
    pub accounts: Vec<String>,
    /// Why it is banned; `None`: not banned.
    #[serde(default)]
    pub banned: Option<String>,
}

/// `POST /api/portal/personas/:persona/ban`: the reason is shown to the persona.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Ban {
    pub reason: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PendingRequest {
    pub app_key: String,
    pub id: String,
    pub persona: String,
    pub subdomain: Option<String>,
    /// `fedlink_core::portal::Request`.
    pub request: crate::portal::Request,
    /// Unix seconds.
    pub at: i64,
    /// An appeal: why moderation declined it (or found no verdict), and
    /// the persona's reasons.
    #[serde(default)]
    pub moderation: Option<String>,
    #[serde(default)]
    pub appeal: Option<String>,
    /// Appealed by the bridge itself: moderation reached no verdict.
    #[serde(default)]
    pub by_system: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Decision {
    pub approve: bool,
    /// Told to the requester on a rejection.
    pub reason: Option<String>,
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
        c.name = "blog".into();
        c.contract = Some(bs58::encode([2u8; 32]).into_string());
        assert!(c.problem().is_some(), "contract is exclusive");
        c.site = None;
        c.feed_path = None;
        assert_eq!(c.problem(), None);
        c.contract = None;
        c.kind = Some("river-room".into());
        assert!(c.problem().is_some(), "kind needs a contract");
    }
}
