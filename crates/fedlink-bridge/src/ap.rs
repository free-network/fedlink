//! The fediverse side: actors, notes, WebFinger, inbox, delivery.
//!
//! Every account is a local actor `https://{host}/users/{user}`: a source
//! `blog` is `@blog@{domain}`, an account the bridge made for an extracted
//! contract, stored as `alice.room`, is `@alice@room.{domain}`. Remote
//! activities are accepted only when they concern us: follows of our accounts,
//! replies, mentions, likes and boosts of our posts, and posts by accounts we
//! follow. Everything accepted lands in the source's inbox shard.

use std::sync::Arc;

use activitypub_federation::activity_queue::queue_activity;
use activitypub_federation::axum::inbox::{ActivityData, receive_activity};
use activitypub_federation::axum::json::FederationJson;
use activitypub_federation::fetch::object_id::ObjectId;
use activitypub_federation::fetch::webfinger::{
    Webfinger, WebfingerLink, build_webfinger_response, webfinger_resolve_actor,
};
use activitypub_federation::kinds::activity::{
    AcceptType, AnnounceType, CreateType, DeleteType, FollowType, LikeType, MoveType, UndoType,
    UpdateType,
};
use activitypub_federation::protocol::helpers::deserialize_one_or_many;
use activitypub_federation::protocol::public_key::PublicKey;
use activitypub_federation::protocol::verification::verify_domains_match;
use activitypub_federation::traits::{ActivityHandler, Actor, Object};
use axum::extract::{Path, Query, Request};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, TimeZone, Utc};
use fedlink_core::Inbound;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::debug;
use url::Url;

use crate::{App, Ctx, db};
#[allow(unused_imports)] // enum_delegate expands to `Data<…>`.
use activitypub_federation::config::Data;

pub const PUBLIC: &str = "https://www.w3.org/ns/activitystreams#Public";
const CONTEXT: &str = "https://www.w3.org/ns/activitystreams";

/// The `@context` of our actors: with the security vocabulary (`publicKey`)
/// and `alsoKnownAs`, which is not in ActivityStreams.
fn actor_context() -> Value {
    json!([
        CONTEXT,
        "https://w3id.org/security/v1",
        {"alsoKnownAs": {"@id": "as:alsoKnownAs", "@type": "@id"}}
    ])
}

/// Handler error: anything, answered as 500 (or 404 via [`not_found`]).
#[derive(Debug)]
pub struct Error(pub anyhow::Error, StatusCode);

impl<T: Into<anyhow::Error>> From<T> for Error {
    fn from(e: T) -> Self {
        Error(e.into(), StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        if self.1.is_server_error() {
            tracing::warn!("request failed: {:#}", self.0);
        }
        (self.1, self.0.to_string()).into_response()
    }
}

fn not_found(what: impl std::fmt::Display) -> Error {
    Error(anyhow::anyhow!("{what} not found"), StatusCode::NOT_FOUND)
}

fn bad_request(what: impl std::fmt::Display) -> Error {
    Error(anyhow::anyhow!("{what}"), StatusCode::BAD_REQUEST)
}

// URLs of local things.

static PLAIN_HTTP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Serve our own URLs as `http://` (the `debug` setting: a bridge tested on
/// loopback without TLS). Set once, at startup.
pub fn set_plain_http(on: bool) {
    let _ = PLAIN_HTTP.set(on);
}

/// The scheme of our own URLs: `https`, or `http` in debug mode.
pub fn scheme() -> &'static str {
    if PLAIN_HTTP.get().copied().unwrap_or(false) {
        "http"
    } else {
        "https"
    }
}

/// `host` as accounts are matched against `domain`: with its port when the
/// domain has one (`localhost:8180`, a test bridge), else without (the port
/// a proxy-less test request carries).
fn match_host<'a>(domain: &str, host: &'a str) -> &'a str {
    if domain.contains(':') {
        host
    } else {
        host.rsplit_once(':').map_or(host, |(h, _)| h)
    }
}

/// Username and host of account `name` (see the module docs).
pub fn account_host(domain: &str, name: &str) -> (String, String) {
    match name.split_once('.') {
        Some((user, source)) => (user.to_owned(), format!("{source}.{domain}")),
        None => (name.to_owned(), domain.to_owned()),
    }
}

/// The account `user` on `host` is stored as, if the host is ours.
pub fn account_name(domain: &str, user: &str, host: &str) -> Option<String> {
    if !fedlink_core::valid_account(user) {
        return None;
    }
    let host = match_host(domain, host);
    if host == domain {
        return Some(user.to_owned());
    }
    let source = host.strip_suffix(domain)?.strip_suffix('.')?;
    fedlink_core::valid_account(source).then(|| format!("{user}.{source}"))
}

/// `@user@host`.
pub fn handle(domain: &str, name: &str) -> String {
    let (user, host) = account_host(domain, name);
    format!("@{user}@{host}")
}

pub fn actor_url(domain: &str, name: &str) -> Url {
    let (user, host) = account_host(domain, name);
    Url::parse(&format!("{}://{host}/users/{user}", scheme()))
        .expect("valid account names make valid URLs")
}

fn sub_url(domain: &str, name: &str, rest: &str) -> Url {
    Url::parse(&format!("{}/{rest}", actor_url(domain, name))).expect("valid URL")
}

/// ActivityPub id of a post. Hashed: feed entry ids can be any string.
pub fn post_url(domain: &str, name: &str, post: &str) -> Url {
    let hash = blake3::hash(post.as_bytes()).to_hex();
    sub_url(domain, name, &format!("posts/{}", &hash[..32]))
}

/// Deterministic, so the Undo of a Follow names the same id.
fn follow_url(domain: &str, name: &str, target: &Url) -> Url {
    let hash = blake3::hash(target.as_str().as_bytes()).to_hex();
    sub_url(domain, name, &format!("follows/{}", &hash[..32]))
}

fn unique_url(domain: &str, name: &str, kind: &str) -> Url {
    sub_url(
        domain,
        name,
        &format!("activities/{kind}/{}", fedlink_core::node::new_id()),
    )
}

/// The account name if `url` is (or is below) one of our actors.
pub fn local_name(domain: &str, url: &Url) -> Option<String> {
    let mut segments = url.path_segments()?;
    if segments.next()? != "users" {
        return None;
    }
    let host = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str()?),
        None => url.host_str()?.to_owned(),
    };
    account_name(domain, segments.next()?, &host)
}

/// The URL of an `icon` or attachment: a string, a Link or Image object
/// (`url` or `href`), or a list of those (the first that works). Only http(s).
fn media_url(v: &Value) -> Option<String> {
    let url = match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => return a.iter().find_map(media_url),
        Value::Object(o) => {
            return o.get("url").and_then(media_url).or_else(|| {
                o.get("href")
                    .and_then(Value::as_str)
                    .and_then(|s| media_url(&json!(s)))
            });
        }
        _ => return None,
    };
    let u = Url::parse(&url).ok()?;
    (matches!(u.scheme(), "https" | "http") && url.len() <= 2048).then(|| u.to_string())
}

/// The author named by `attributedTo`: a URL, an object, or a list (the
/// first Person, else the first).
fn attributed_to(v: &Value) -> Option<Url> {
    match v {
        Value::Array(a) => a
            .iter()
            .find(|x| x.get("type").and_then(Value::as_str) == Some("Person"))
            .or_else(|| a.first())
            .and_then(object_id),
        other => object_id(other),
    }
}

/// A URL a portal outbox names (a post to like or answer, an account to
/// follow): http(s) only (http only in debug mode, see [`scheme`]), with a
/// host, no credentials, and not one of ours. The reason when not.
pub fn remote_url(domain: &str, s: &str) -> Result<Url, String> {
    let s = s.trim();
    if s.len() > 2048 {
        return Err("the URL is too long".into());
    }
    let url = Url::parse(s).map_err(|e| format!("{s}: not a URL ({e})"))?;
    if !(url.scheme() == "https" || url.scheme() == "http" && scheme() == "http") {
        return Err(format!("{s}: only https URLs"));
    }
    let Some(host) = url.host_str() else {
        return Err(format!("{s}: no host"));
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("{s}: credentials in the URL"));
    }
    let host_port = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };
    let host = match_host(domain, &host_port);
    if host == domain || host.ends_with(&format!(".{domain}")) {
        return Err(format!("{s}: that is this bridge"));
    }
    Ok(url)
}

/// A remote account to follow: `user@host` (or `@user@host`) or an actor
/// URL ([`remote_url`]). Returned as given, trimmed; the reason when not.
pub fn follow_target(domain: &str, s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.starts_with("https://") || s.starts_with("http://") {
        return remote_url(domain, s).map(String::from);
    }
    let handle = s.trim_start_matches('@');
    let valid = handle.split_once('@').is_some_and(|(user, host)| {
        !user.is_empty()
            && user.len() <= 64
            && user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            && !host.is_empty()
            && host.len() <= 253
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
    });
    if !valid {
        return Err(format!("{s}: not user@host or an account URL"));
    }
    let host = handle.split_once('@').map(|(_, h)| h).unwrap_or_default();
    let host = match_host(domain, host);
    if host == domain || host.ends_with(&format!(".{domain}")) {
        return Err(format!("{s}: that is an account of this bridge"));
    }
    Ok(s.to_owned())
}

/// The actors an `alsoKnownAs` names: one or a list, by id or inline.
fn aliases(v: &Value) -> Vec<Url> {
    match v {
        Value::Array(a) => a.iter().filter_map(object_id).collect(),
        other => object_id(other).into_iter().collect(),
    }
}

/// The id of an object given inline or by reference.
fn object_id(v: &Value) -> Option<Url> {
    match v {
        Value::String(s) => Url::parse(s).ok(),
        Value::Object(o) => o
            .get("id")
            .and_then(Value::as_str)
            .and_then(|s| Url::parse(s).ok()),
        _ => None,
    }
}

// Actors.

/// The bridge's own actor, `{scheme}://{domain}/actor`: an Application
/// named [`INSTANCE_USERNAME`] (with a dot, so no account can be named so;
/// Mastodon's is `mastodon.internal`). It signs
/// the bridge's fetches, which GoToSocial and Mastodon in secure mode
/// require.
pub const INSTANCE_USERNAME: &str = "fedlink.bridge";

pub fn instance_url(domain: &str) -> Url {
    Url::parse(&format!("{}://{domain}/actor", scheme())).expect("valid URL")
}

/// The instance actor with its keypair (PEM), see [`instance_url`].
pub fn instance_actor(domain: &str, private_key: &str, public_key: &str) -> DbActor {
    let inbox = Url::parse(&format!("{}://{domain}/inbox", scheme())).expect("valid URL");
    DbActor {
        id: instance_url(domain),
        key: String::new(),
        username: INSTANCE_USERNAME.to_owned(),
        group: false,
        handle: format!("@{INSTANCE_USERNAME}@{domain}"),
        name: Some("fedlink".into()),
        summary: None,
        inbox: inbox.clone(),
        shared_inbox: Some(inbox),
        public_key: public_key.to_owned(),
        private_key: Some(private_key.to_owned()),
        fetched_at: None,
        avatar: None,
        icon: None,
        profile: None,
        also_known_as: Vec::new(),
    }
}

#[derive(Clone, Debug)]
pub struct DbActor {
    pub id: Url,
    /// Account name of a local actor (see the module docs).
    pub key: String,
    pub username: String,
    /// The group account of an extracted contract.
    pub group: bool,
    pub handle: String,
    pub name: Option<String>,
    pub summary: Option<String>,
    pub inbox: Url,
    pub shared_inbox: Option<Url>,
    pub public_key: String,
    pub private_key: Option<String>,
    pub fetched_at: Option<DateTime<Utc>>,
    /// A local account's avatar: a media ref.
    pub avatar: Option<String>,
    /// A remote account's avatar: its URL.
    pub icon: Option<String>,
    /// A remote account's profile page.
    pub profile: Option<String>,
    /// Actors this one also is (`alsoKnownAs`): a local account's, or a
    /// remote one's as just fetched (not stored).
    pub also_known_as: Vec<Url>,
}

impl DbActor {
    pub fn local(domain: &str, s: &db::Source) -> Self {
        let name = &s.config.name;
        let (user, host) = account_host(domain, name);
        DbActor {
            id: actor_url(domain, name),
            key: name.clone(),
            group: s.parent.is_some() && s.author.is_none(),
            handle: format!("@{user}@{host}"),
            username: user,
            name: s.config.display_name.clone(),
            summary: s.config.summary.clone(),
            inbox: sub_url(domain, name, "inbox"),
            shared_inbox: Some(
                Url::parse(&format!("{}://{host}/inbox", scheme())).expect("valid URL"),
            ),
            public_key: s.public_key.clone(),
            private_key: Some(s.private_key.clone()),
            fetched_at: None,
            avatar: s.avatar.clone(),
            icon: None,
            profile: None,
            also_known_as: s
                .also_known_as
                .iter()
                .filter_map(|u| Url::parse(u).ok())
                .collect(),
        }
    }

    pub fn as_inbound(&self) -> fedlink_core::Actor {
        fedlink_core::Actor {
            id: self.id.to_string(),
            handle: self.handle.clone(),
            name: self.name.clone(),
            avatar: self.icon.clone(),
            url: self.profile.clone(),
        }
    }

    fn delivery_inbox(&self) -> Url {
        self.shared_inbox
            .clone()
            .unwrap_or_else(|| self.inbox.clone())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Person {
    #[serde(rename = "type")]
    kind: String,
    id: ObjectId<DbActor>,
    preferred_username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    inbox: Url,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outbox: Option<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    followers: Option<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoints: Option<Endpoints>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon: Option<Value>,
    /// The profile page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<Value>,
    /// Kept loose, so an odd value does not refuse the actor (see [`aliases`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    also_known_as: Option<Value>,
    public_key: PublicKey,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Endpoints {
    #[serde(default)]
    shared_inbox: Option<Url>,
}

#[async_trait::async_trait]
impl Object for DbActor {
    type DataType = Arc<App>;
    type Kind = Person;
    type Error = Error;

    fn last_refreshed_at(&self) -> Option<DateTime<Utc>> {
        // Local actors are never refetched.
        Some(self.fetched_at.unwrap_or_else(Utc::now))
    }

    async fn read_from_id(id: Url, data: &Ctx) -> Result<Option<Self>, Error> {
        if id == data.instance.id {
            return Ok(Some(data.instance.clone()));
        }
        if let Some(name) = local_name(&data.domain, &id) {
            if id != actor_url(&data.domain, &name) {
                return Ok(None);
            }
            return Ok(data
                .db
                .source(&name)
                .await?
                .filter(|s| s.is_account())
                .map(|s| DbActor::local(&data.domain, &s)));
        }
        let Some(a) = data.db.actor(id.as_str()).await? else {
            return Ok(None);
        };
        Ok(Some(DbActor {
            id: Url::parse(&a.id)?,
            key: String::new(),
            group: false,
            username: a
                .handle
                .trim_start_matches('@')
                .split('@')
                .next()
                .unwrap_or_default()
                .to_owned(),
            handle: a.handle,
            name: a.name,
            summary: None,
            inbox: Url::parse(&a.inbox)?,
            shared_inbox: a.shared_inbox.as_deref().map(Url::parse).transpose()?,
            public_key: a.public_key,
            private_key: None,
            fetched_at: Utc.timestamp_opt(a.fetched_at, 0).single(),
            avatar: None,
            icon: a.avatar,
            profile: a.url,
            also_known_as: Vec::new(),
        }))
    }

    async fn into_json(self, data: &Ctx) -> Result<Person, Error> {
        Ok(Person {
            kind: if self.group { "Group" } else { "Person" }.into(),
            id: self.id.clone().into(),
            preferred_username: self.username.clone(),
            name: self.name.clone(),
            summary: self.summary.clone(),
            inbox: self.inbox.clone(),
            outbox: Some(sub_url(&data.domain, &self.key, "outbox")),
            followers: Some(sub_url(&data.domain, &self.key, "followers")),
            endpoints: Some(Endpoints {
                shared_inbox: self.shared_inbox.clone(),
            }),
            icon: self
                .avatar
                .as_ref()
                .map(|r| json!({"type": "Image", "url": crate::media::url(&data.domain, r)})),
            url: None,
            also_known_as: (!self.also_known_as.is_empty()).then(|| json!(self.also_known_as)),
            public_key: self.public_key(),
        })
    }

    async fn verify(json: &Person, expected_domain: &Url, _data: &Ctx) -> Result<(), Error> {
        verify_domains_match(json.id.inner(), expected_domain)?;
        Ok(())
    }

    async fn from_json(json: Person, data: &Ctx) -> Result<Self, Error> {
        // With the port, when there is one (a test peer on loopback).
        let id = json.id.inner();
        let host = match id.port() {
            Some(p) => format!("{}:{p}", id.host_str().unwrap_or_default()),
            None => id.host_str().unwrap_or_default().to_owned(),
        };
        let shared_inbox = json.endpoints.and_then(|e| e.shared_inbox);
        let actor = DbActor {
            id: json.id.into_inner(),
            key: String::new(),
            group: false,
            handle: format!("@{}@{host}", json.preferred_username),
            username: json.preferred_username,
            name: json.name.map(|n| ammonia::clean_text(&n)),
            summary: None,
            inbox: json.inbox,
            shared_inbox,
            public_key: json.public_key.public_key_pem,
            private_key: None,
            fetched_at: Some(Utc::now()),
            avatar: None,
            icon: json.icon.as_ref().and_then(media_url),
            profile: json.url.as_ref().and_then(media_url),
            also_known_as: json.also_known_as.as_ref().map(aliases).unwrap_or_default(),
        };
        data.db
            .upsert_actor(&db::RemoteActor {
                id: actor.id.to_string(),
                handle: actor.handle.clone(),
                name: actor.name.clone(),
                inbox: actor.inbox.to_string(),
                shared_inbox: actor.shared_inbox.as_ref().map(Url::to_string),
                public_key: actor.public_key.clone(),
                fetched_at: Utc::now().timestamp(),
                avatar: actor.icon.clone(),
                url: actor.profile.clone(),
            })
            .await?;
        Ok(actor)
    }
}

impl Actor for DbActor {
    fn id(&self) -> Url {
        self.id.clone()
    }
    fn public_key_pem(&self) -> &str {
        &self.public_key
    }
    fn private_key_pem(&self) -> Option<String> {
        self.private_key.clone()
    }
    fn inbox(&self) -> Url {
        self.inbox.clone()
    }
    fn shared_inbox(&self) -> Option<Url> {
        self.shared_inbox.clone()
    }
}

// Notes we publish.

pub fn note_json(domain: &str, name: &str, p: &db::Post) -> Value {
    let mut note = json!({
        "type": "Note",
        "id": p.ap_id,
        "attributedTo": actor_url(domain, name),
        "to": [PUBLIC],
        "cc": [sub_url(domain, name, "followers")],
        "content": p.content,
        "published": Utc.timestamp_opt(p.published, 0).single().unwrap_or_default().to_rfc3339(),
    });
    if let Some(t) = p.updated.and_then(|t| Utc.timestamp_opt(t, 0).single()) {
        note["updated"] = json!(t.to_rfc3339());
    }
    if let Some(r) = &p.in_reply_to {
        note["inReplyTo"] = json!(r);
    }
    if let Some(u) = &p.url {
        note["url"] = json!(u);
    }
    // A quote post (FEP-044f `quote`; `quoteUrl` and `_misskey_quote` for older servers).
    if let Some(q) = &p.quote {
        note["quote"] = json!(q);
        note["quoteUrl"] = json!(q);
        note["_misskey_quote"] = json!(q);
    }
    if !p.attachments.is_empty() {
        note["attachment"] = p
            .attachments
            .iter()
            .map(|r| json!({"type": "Document", "url": crate::media::url(domain, r)}))
            .collect();
    }
    let tags = mention_tags(&p.content);
    if !tags.is_empty() {
        note["tag"] = json!(tags);
    }
    if p.sensitive {
        note["sensitive"] = json!(true);
        note["summary"] = json!("NSFW");
    }
    note
}

/// `Mention` tags for the mention links in post HTML
/// (`<a href="https://host/@user" class="u-url mention">`, as
/// `extract::link_mentions` writes them).
pub fn mention_tags(content: &str) -> Vec<Value> {
    const END: &str = r#"" class="u-url mention">"#;
    let mut tags = Vec::new();
    for part in content.split(r#"<a href=""#).skip(1) {
        let Some((target, _)) = part.split_once(END) else {
            continue;
        };
        // http:// only from a bridge in debug mode, or a peer it tests with.
        let Some((scheme, target)) = target
            .strip_prefix("https://")
            .map(|t| ("https", t))
            .or_else(|| target.strip_prefix("http://").map(|t| ("http", t)))
        else {
            continue;
        };
        let Some((host, user)) = target.split_once("/@") else {
            continue;
        };
        let tag = json!({
            "type": "Mention",
            "href": format!("{scheme}://{host}/users/{user}"),
            "name": format!("@{user}@{host}"),
        });
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    tags
}

// Sending.

/// An activity we send, as plain JSON.
#[derive(Serialize, Debug)]
struct Outgoing {
    #[serde(skip)]
    id: Url,
    #[serde(skip)]
    actor: Url,
    #[serde(flatten)]
    json: Value,
}

#[async_trait::async_trait]
impl ActivityHandler for Outgoing {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        &self.actor
    }
    // queue_activity needs an ActivityHandler; an Outgoing is never received.
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        Err(anyhow::anyhow!("outgoing activities are not received").into())
    }
    async fn receive(self, _: &Ctx) -> Result<(), Error> {
        Err(anyhow::anyhow!("outgoing activities are not received").into())
    }
}

/// Queue `activity` (JSON with an `id`) from `from` to `inboxes`.
pub async fn send(
    data: &Ctx,
    from: &DbActor,
    mut activity: Value,
    inboxes: Vec<Url>,
) -> anyhow::Result<()> {
    if inboxes.is_empty() {
        return Ok(());
    }
    if activity.get("@context").is_none() {
        activity["@context"] = json!(CONTEXT);
    }
    activity["actor"] = json!(from.id);
    let id = activity["id"]
        .as_str()
        .and_then(|s| Url::parse(s).ok())
        .ok_or_else(|| anyhow::anyhow!("activity without id"))?;
    let outgoing = Outgoing {
        id,
        actor: from.id.clone(),
        json: activity,
    };
    queue_activity(&outgoing, from, inboxes, data).await?;
    Ok(())
}

pub async fn follower_inboxes(data: &Ctx, name: &str) -> anyhow::Result<Vec<Url>> {
    let mut out: Vec<Url> = Vec::new();
    for i in data.db.follower_inboxes(name).await? {
        out.push(Url::parse(&i)?);
    }
    Ok(out)
}

/// Create, Update or Delete of one of our posts, to the source's followers.
pub async fn send_post(data: &Ctx, from: &DbActor, kind: &str, p: &db::Post) -> anyhow::Result<()> {
    let object = if kind == "Delete" {
        json!({ "type": "Tombstone", "id": p.ap_id })
    } else {
        note_json(&data.domain, &from.key, p)
    };
    let mut inboxes = follower_inboxes(data, &from.key).await?;
    let mut cc = vec![json!(sub_url(&data.domain, &from.key, "followers"))];
    // A reply to another server's post goes to its author too.
    if let Some(parent) = p.in_reply_to.as_deref().and_then(|r| Url::parse(r).ok())
        && local_name(&data.domain, &parent).is_none()
    {
        match note_author(data, &parent).await {
            Ok(author) => {
                cc.push(json!(author.id));
                let inbox = author.delivery_inbox();
                if !inboxes.contains(&inbox) {
                    inboxes.push(inbox);
                }
            }
            Err(e) => tracing::warn!("the author of {parent}: {e:#}"),
        }
    }
    let activity = json!({
        "type": kind,
        "id": unique_url(&data.domain, &from.key, &kind.to_lowercase()),
        "to": [PUBLIC],
        "cc": cc,
        "object": object,
    });
    send(data, from, activity, inboxes).await
}

/// The author of remote post `object` ([`remote_note`]).
pub async fn note_author(data: &Ctx, object: &Url) -> anyhow::Result<DbActor> {
    Ok(remote_note(data, object).await?.1)
}

/// The ActivityPub id and the author of remote post `object`, given by its id
/// or its web address: the account an inbox note of it named, else the post's
/// `attributedTo` as fetched (on the post's server).
pub async fn remote_note(data: &Ctx, object: &Url) -> anyhow::Result<(Url, DbActor)> {
    let named = match data.db.inbox_entry_of(object.as_str()).await? {
        Some(entry) => match serde_json::from_str::<Inbound>(&entry) {
            Ok(Inbound::Note { actor, .. }) => Url::parse(&actor.id).ok(),
            _ => None,
        },
        None => None,
    };
    let (id, author) = match named {
        Some(a) => (object.clone(), a),
        None => {
            let fetched =
                activitypub_federation::fetch::fetch_object_http::<_, Value>(object, data).await?;
            let author = fetched
                .object
                .get("attributedTo")
                .and_then(attributed_to)
                .ok_or_else(|| anyhow::anyhow!("{object} names no author"))?;
            // The fetch followed redirects and checked that this is the post's id.
            verify_domains_match(&author, &fetched.url)?;
            (fetched.url, author)
        }
    };
    let author = ObjectId::<DbActor>::from(author)
        .dereference(data)
        .await
        .map_err(|e| e.0)?;
    Ok((id, author))
}

/// `from` likes remote post `object` by `author`, or takes the like back.
pub async fn send_like(
    data: &Ctx,
    from: &DbActor,
    object: &Url,
    author: &DbActor,
    undo: bool,
) -> anyhow::Result<()> {
    // Deterministic, so it can be undone later.
    let hash = blake3::hash(object.as_str().as_bytes()).to_hex();
    let like = json!({
        "type": "Like",
        "id": sub_url(&data.domain, &from.key, &format!("likes/{}", &hash[..32])),
        "actor": from.id,
        "object": object,
    });
    let activity = if undo {
        json!({ "type": "Undo", "id": unique_url(&data.domain, &from.key, "undo"), "actor": from.id, "object": like })
    } else {
        like
    };
    send(data, from, activity, vec![author.delivery_inbox()]).await
}

/// The group account boosts `p` (another account's post) to its followers.
/// Boosts `object` (an ActivityPub id), or undoes that boost.
pub async fn send_boost(
    data: &Ctx,
    actor: &DbActor,
    object: &str,
    undo: bool,
) -> anyhow::Result<()> {
    // Deterministic, so it can be undone later.
    let hash = blake3::hash(object.as_bytes()).to_hex();
    let announce = json!({
        "type": "Announce",
        "id": sub_url(&data.domain, &actor.key, &format!("boosts/{}", &hash[..32])),
        "actor": actor.id,
        "to": [PUBLIC],
        "cc": [sub_url(&data.domain, &actor.key, "followers")],
        "object": object,
        "published": Utc::now().to_rfc3339(),
    });
    let activity = if undo {
        json!({ "type": "Undo", "id": unique_url(&data.domain, &actor.key, "undo"), "actor": actor.id, "object": announce })
    } else {
        announce
    };
    send(
        data,
        actor,
        activity,
        follower_inboxes(data, &actor.key).await?,
    )
    .await
}

fn follow_json(domain: &str, from: &DbActor, target: &DbActor) -> Value {
    json!({
        "type": "Follow",
        "id": follow_url(domain, &from.key, &target.id),
        "actor": from.id,
        "object": target.id,
    })
}

pub async fn send_follow(
    data: &Ctx,
    from: &DbActor,
    target: &DbActor,
    undo: bool,
) -> anyhow::Result<()> {
    let follow = follow_json(&data.domain, from, target);
    let activity = if undo {
        json!({ "type": "Undo", "id": unique_url(&data.domain, &from.key, "undo"), "object": follow })
    } else {
        follow
    };
    send(data, from, activity, vec![target.inbox.clone()]).await
}

/// A remote account by `user@host`, `@user@host` or actor URL.
pub async fn resolve(data: &Ctx, target: &str) -> anyhow::Result<DbActor> {
    if target.starts_with("https://") || target.starts_with("http://") {
        return ObjectId::<DbActor>::parse(target)?
            .dereference(data)
            .await
            .map_err(|e| e.0);
    }
    webfinger_resolve_actor::<Arc<App>, DbActor>(target.trim_start_matches('@'), data)
        .await
        .map_err(|e| e.0)
}

/// Most aliases an account has.
const MAX_ALIASES: usize = 10;

/// Sets the accounts account `name` also is (`alsoKnownAs`), given as
/// `user@host` or actor URLs, and sends its followers the new profile. The
/// actor ids, or why not (one does not resolve, too many).
pub async fn set_aliases(
    data: &Ctx,
    name: &str,
    aliases: &[String],
) -> anyhow::Result<Result<Vec<String>, String>> {
    if aliases.len() > MAX_ALIASES {
        return Ok(Err(format!("at most {MAX_ALIASES} aliases")));
    }
    let mut ids: Vec<String> = Vec::new();
    for a in aliases {
        let a = match follow_target(&data.domain, a) {
            Ok(a) => a,
            Err(e) => return Ok(Err(e)),
        };
        match resolve(data, &a).await {
            Ok(actor) if !ids.contains(&actor.id.to_string()) => ids.push(actor.id.to_string()),
            Ok(_) => {}
            Err(e) => return Ok(Err(format!("{a}: {e:#}"))),
        }
    }
    data.db.set_aliases(name, &ids).await?;
    if let Some(s) = data.db.source(name).await?
        && s.config.enabled
        && s.is_account()
    {
        send_profile(data, &DbActor::local(&data.domain, &s)).await?;
    }
    Ok(Ok(ids))
}

/// `Update` of a local actor's profile, to its followers: their servers
/// show the change without refetching.
pub async fn send_profile(data: &Ctx, actor: &DbActor) -> anyhow::Result<()> {
    let mut person = serde_json::to_value(actor.clone().into_json(data).await.map_err(|e| e.0)?)?;
    person["@context"] = actor_context();
    let activity = json!({
        "@context": actor_context(),
        "type": "Update",
        "id": unique_url(&data.domain, &actor.key, "update"),
        "to": [PUBLIC],
        "object": person,
    });
    send(
        data,
        actor,
        activity,
        follower_inboxes(data, &actor.key).await?,
    )
    .await
}

// Receiving.

#[derive(Deserialize, Serialize, Debug)]
#[serde(untagged)]
#[enum_delegate::implement(ActivityHandler)]
pub enum Incoming {
    Follow(Follow),
    Accept(Accept),
    Undo(Undo),
    Create(NoteActivity<CreateType>),
    Update(NoteActivity<UpdateType>),
    Like(React<LikeType>),
    Announce(React<AnnounceType>),
    Delete(Delete),
    Move(Move),
    /// Anything else is acknowledged and dropped.
    Other(Other),
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Follow {
    id: Url,
    actor: ObjectId<DbActor>,
    #[serde(rename = "type")]
    kind: FollowType,
    object: Url,
}

#[async_trait::async_trait]
impl ActivityHandler for Follow {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        verify_domains_match(&self.id, self.actor.inner())?;
        Ok(())
    }
    async fn receive(self, data: &Ctx) -> Result<(), Error> {
        let name = local_name(&data.domain, &self.object)
            .ok_or_else(|| bad_request("follow of a non-local actor"))?;
        let source = enabled_source(data, &name).await?;
        let local = DbActor::local(&data.domain, &source);
        let follower = self.actor.dereference(data).await?;
        data.db
            .add_follower(
                &name,
                follower.id.as_str(),
                follower.delivery_inbox().as_str(),
            )
            .await?;
        let accept = json!({
            "type": "Accept",
            "id": unique_url(&data.domain, &name, "accept"),
            "object": serde_json::to_value(&self)?,
        });
        send(data, &local, accept, vec![follower.inbox.clone()]).await?;
        add_inbound(
            data,
            &name,
            self.id.as_str(),
            Inbound::Followed {
                actor: follower.as_inbound(),
            },
        )
        .await
    }
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Accept {
    id: Url,
    actor: ObjectId<DbActor>,
    #[serde(rename = "type")]
    kind: AcceptType,
    object: Value,
}

#[async_trait::async_trait]
impl ActivityHandler for Accept {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        verify_domains_match(&self.id, self.actor.inner())?;
        Ok(())
    }
    async fn receive(self, data: &Ctx) -> Result<(), Error> {
        // Our Follow, by id or inline: its id names the following account.
        let Some(follow) = object_id(&self.object) else {
            return Err(bad_request("Accept without object"));
        };
        match local_name(&data.domain, &follow) {
            Some(name) if follow == follow_url(&data.domain, &name, self.actor.inner()) => {
                data.db
                    .accept_following(&name, self.actor.inner().as_str())
                    .await?;
                Ok(())
            }
            _ => {
                debug!("ignoring Accept of {follow}");
                Ok(())
            }
        }
    }
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Undo {
    id: Url,
    actor: ObjectId<DbActor>,
    #[serde(rename = "type")]
    kind: UndoType,
    object: Value,
}

#[async_trait::async_trait]
impl ActivityHandler for Undo {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        verify_domains_match(&self.id, self.actor.inner())?;
        // An actor can only undo its own activities.
        let undone = object_id(&self.object).ok_or_else(|| bad_request("Undo without object"))?;
        verify_domains_match(&undone, self.actor.inner())?;
        Ok(())
    }
    async fn receive(self, data: &Ctx) -> Result<(), Error> {
        let undone = object_id(&self.object).ok_or_else(|| bad_request("Undo without object"))?;
        if self.object.get("type").and_then(Value::as_str) == Some("Follow")
            && let Some(target) = self.object.get("object").and_then(object_id)
            && let Some(name) = local_name(&data.domain, &target)
        {
            data.db
                .remove_follower(&name, self.actor.inner().as_str())
                .await?;
        }
        // Retracts the Followed, Like or Announce entry it created.
        if data.db.inbox_remove(undone.as_str()).await? {
            data.inbox_changed.notify_one();
        }
        Ok(())
    }
}

/// A note as received: only what is shown in the inbox.
#[derive(Deserialize, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct NoteIn {
    id: Url,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    in_reply_to: Option<Url>,
    #[serde(default)]
    url: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_one_or_many")]
    to: Vec<Value>,
    #[serde(default, deserialize_with = "deserialize_one_or_many")]
    cc: Vec<Value>,
    #[serde(default)]
    sensitive: Option<bool>,
    #[serde(default)]
    summary: Option<String>,
    /// One or many; kept loose so an odd value does not refuse the note.
    #[serde(default)]
    attachment: Option<Value>,
    #[serde(default)]
    published: Option<String>,
}

impl NoteIn {
    fn is_post(&self) -> bool {
        matches!(self.kind.as_str(), "Note" | "Article" | "Page" | "Question")
    }

    fn url(&self) -> Option<String> {
        match &self.url {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Object(o)) => o.get("href").and_then(Value::as_str).map(str::to_owned),
            Some(Value::Array(a)) => a.iter().find_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Object(o) => o.get("href").and_then(Value::as_str).map(str::to_owned),
                _ => None,
            }),
            _ => None,
        }
    }

    /// Addressed to everyone (listed or not).
    fn is_public(&self) -> bool {
        let public = |v: &Value| matches!(v.as_str(), Some(PUBLIC | "as:Public" | "Public"));
        // A list arrives as one `Value`, itself an array.
        self.to
            .iter()
            .chain(&self.cc)
            .any(|v| public(v) || v.as_array().is_some_and(|a| a.iter().any(public)))
    }

    fn content(&self) -> String {
        ammonia::clean(self.content.as_deref().unwrap_or_default())
    }

    /// The content warning: HTML text without tags.
    fn summary(&self) -> Option<String> {
        let s = ammonia::Builder::empty()
            .clean(self.summary.as_deref()?)
            .to_string();
        let s = s.trim();
        (!s.is_empty()).then(|| s.chars().take(500).collect())
    }

    /// Its media, at most [`MAX_ATTACHMENTS`].
    fn attachments(&self) -> Vec<fedlink_core::Attachment> {
        let items = match &self.attachment {
            Some(Value::Array(a)) => a.iter().collect(),
            Some(v @ Value::Object(_)) => vec![v],
            _ => Vec::new(),
        };
        items
            .into_iter()
            .filter_map(|a| {
                Some(fedlink_core::Attachment {
                    url: media_url(a.get("url").unwrap_or(a))?,
                    media_type: a
                        .get("mediaType")
                        .and_then(Value::as_str)
                        .filter(|t| t.len() <= 100)
                        .map(str::to_owned),
                    description: a
                        .get("name")
                        .and_then(Value::as_str)
                        .map(|n| n.chars().filter(|c| !c.is_control()).take(1500).collect()),
                    contract: None,
                })
            })
            .take(MAX_ATTACHMENTS)
            .collect()
    }

    /// The note as an inbox entry, for an account it answers (`reply_to`:
    /// our post) or that sees it otherwise.
    fn inbound(&self, author: &DbActor, reply_to: Option<String>) -> Inbound {
        Inbound::Note {
            object: self.id.to_string(),
            actor: author.as_inbound(),
            content: self.content(),
            url: self.url(),
            // Another server's post it answers; ours is `reply_to`.
            in_reply_to: match reply_to {
                Some(_) => None,
                None => self.in_reply_to.as_ref().map(Url::to_string),
            },
            reply_to,
            sensitive: self.sensitive.unwrap_or(false),
            summary: self.summary(),
            attachments: self.attachments(),
            published: self
                .published
                .as_deref()
                .and_then(|p| DateTime::parse_from_rfc3339(p).ok())
                .and_then(|t| u64::try_from(t.timestamp()).ok()),
        }
    }
}

/// Most media files of a note kept in an inbox entry.
const MAX_ATTACHMENTS: usize = 8;

#[derive(Deserialize, Serialize, Debug)]
pub struct NoteActivity<K> {
    id: Url,
    actor: ObjectId<DbActor>,
    #[serde(rename = "type")]
    kind: K,
    object: NoteIn,
}

impl<K> NoteActivity<K> {
    fn check(&self) -> Result<(), Error> {
        verify_domains_match(&self.id, self.actor.inner())?;
        verify_domains_match(&self.object.id, self.actor.inner())?;
        Ok(())
    }

    /// Copies its pictures to Freenet when it is public and by an account one
    /// of ours follows: a stranger's mention makes the bridge store nothing.
    async fn copy_pictures(&self, data: &Ctx) -> Result<(), Error> {
        let author = self.actor.inner().as_str();
        if self.object.is_public() && !data.db.sources_following(author).await?.is_empty() {
            crate::media_copy::spawn(Arc::clone(data), self.object.id.to_string());
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ActivityHandler for NoteActivity<CreateType> {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        self.check()
    }
    async fn receive(self, data: &Ctx) -> Result<(), Error> {
        if !self.object.is_post() {
            debug!("ignoring Create of a {}", self.object.kind);
            return Ok(());
        }
        // (source, our post it replies to)
        let mut targets: Vec<(String, Option<String>)> = Vec::new();
        if let Some(parent) = &self.object.in_reply_to
            && let Some((source, post)) = data.db.post_by_ap_id(parent.as_str()).await?
        {
            targets.push((source, Some(post.post)));
        }
        // Addressed to one of our accounts (a mention), or by an account one follows.
        let mentioned = self
            .object
            .to
            .iter()
            .chain(&self.object.cc)
            .filter_map(object_id)
            .filter_map(|u| {
                let name = local_name(&data.domain, &u)?;
                (u == actor_url(&data.domain, &name)).then_some(name)
            });
        let mentioned: Vec<String> = mentioned.collect();
        for source in mentioned.into_iter().chain(
            data.db
                .sources_following(self.actor.inner().as_str())
                .await?,
        ) {
            if !targets.iter().any(|(s, _)| *s == source) {
                targets.push((source, None));
            }
        }
        if targets.is_empty() {
            debug!("ignoring {}: not addressed to us", self.object.id);
            return Ok(());
        }
        let author = self.actor.dereference(data).await?;
        for (source, reply_to) in targets {
            let entry = self.object.inbound(&author, reply_to);
            add_inbound(data, &source, self.object.id.as_str(), entry).await?;
        }
        self.copy_pictures(data).await
    }
}

#[async_trait::async_trait]
impl ActivityHandler for NoteActivity<UpdateType> {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        self.check()
    }
    async fn receive(self, data: &Ctx) -> Result<(), Error> {
        if !self.object.is_post() {
            debug!("ignoring Update of a {}", self.object.kind);
            return Ok(());
        }
        let content = self.object.content();
        let (sensitive, summary, attachments) = (
            self.object.sensitive.unwrap_or(false),
            self.object.summary(),
            self.object.attachments(),
        );
        let changed = data
            .db
            .inbox_replace(self.object.id.as_str(), |old| {
                let mut entry: Inbound = serde_json::from_str(old).ok()?;
                if let Inbound::Note {
                    content: c,
                    sensitive: s,
                    summary: w,
                    attachments: a,
                    ..
                } = &mut entry
                {
                    *c = content.clone();
                    *s = sensitive;
                    *w = summary.clone();
                    let old = std::mem::replace(a, attachments.clone());
                    crate::media_copy::keep_copies(&old, a);
                }
                serde_json::to_string(&entry).ok()
            })
            .await?;
        if changed {
            data.inbox_changed.notify_one();
            self.copy_pictures(data).await?;
        }
        Ok(())
    }
}

/// Like or Announce.
#[derive(Deserialize, Serialize, Debug)]
pub struct React<K> {
    id: Url,
    actor: ObjectId<DbActor>,
    #[serde(rename = "type")]
    kind: K,
    object: Value,
}

impl<K> React<K> {
    async fn record(self, data: &Ctx, boost: bool) -> Result<(), Error> {
        let Some(target) = object_id(&self.object) else {
            return Err(bad_request("missing object"));
        };
        let Some((source, post)) = data.db.post_by_ap_id(target.as_str()).await? else {
            debug!("ignoring reaction to {target}: not ours");
            return Ok(());
        };
        let actor = self.actor.dereference(data).await?.as_inbound();
        let entry = if boost {
            Inbound::Boost {
                actor,
                post: post.post,
            }
        } else {
            Inbound::Like {
                actor,
                post: post.post,
            }
        };
        add_inbound(data, &source, self.id.as_str(), entry).await
    }
}

#[async_trait::async_trait]
impl ActivityHandler for React<LikeType> {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        verify_domains_match(&self.id, self.actor.inner())?;
        Ok(())
    }
    async fn receive(self, data: &Ctx) -> Result<(), Error> {
        self.record(data, false).await
    }
}

#[async_trait::async_trait]
impl ActivityHandler for React<AnnounceType> {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        verify_domains_match(&self.id, self.actor.inner())?;
        Ok(())
    }
    async fn receive(self, data: &Ctx) -> Result<(), Error> {
        self.record(data, true).await
    }
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Delete {
    id: Url,
    actor: ObjectId<DbActor>,
    #[serde(rename = "type")]
    kind: DeleteType,
    object: Value,
}

#[async_trait::async_trait]
impl ActivityHandler for Delete {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        let deleted =
            object_id(&self.object).ok_or_else(|| bad_request("Delete without object"))?;
        verify_domains_match(&deleted, self.actor.inner())?;
        Ok(())
    }
    async fn receive(self, data: &Ctx) -> Result<(), Error> {
        let deleted =
            object_id(&self.object).ok_or_else(|| bad_request("Delete without object"))?;
        if data.db.inbox_remove(deleted.as_str()).await? {
            data.inbox_changed.notify_one();
        }
        Ok(())
    }
}

/// An account our accounts follow moved to `target`: they follow that one
/// instead, if it names the old one in its `alsoKnownAs`.
#[derive(Deserialize, Serialize, Debug)]
pub struct Move {
    id: Url,
    actor: ObjectId<DbActor>,
    #[serde(rename = "type")]
    kind: MoveType,
    object: Url,
    target: ObjectId<DbActor>,
}

#[async_trait::async_trait]
impl ActivityHandler for Move {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        verify_domains_match(&self.id, self.actor.inner())?;
        if self.object != *self.actor.inner() {
            return Err(bad_request("a Move of another account"));
        }
        Ok(())
    }
    async fn receive(self, data: &Ctx) -> Result<(), Error> {
        let old = self.actor.inner();
        let followers = data.db.sources_following_any(old.as_str()).await?;
        if followers.is_empty() {
            debug!("ignoring the move of {old}: nobody here follows it");
            return Ok(());
        }
        // Fresh, as Mastodon does: the alias may be new.
        let target = self.target.dereference_forced(data).await?;
        if !target.also_known_as.contains(old) {
            return Err(bad_request(format!(
                "{} does not name {old} in alsoKnownAs",
                target.id
            )));
        }
        let old_actor = self.actor.dereference(data).await?;
        for name in followers {
            let Some(s) = data.db.source(&name).await?.filter(|s| s.is_account()) else {
                continue;
            };
            let local = DbActor::local(&data.domain, &s);
            if let Err(e) = send_follow(data, &local, &old_actor, true).await {
                tracing::warn!(account = %name, "unfollowing {old} after its move: {e:#}");
            }
            data.db.remove_following(&name, old.as_str()).await?;
            send_follow(data, &local, &target, false).await?;
            data.db.add_following(&name, target.id.as_str()).await?;
            tracing::info!(account = %name, "{old} moved: following {} now", target.id);
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Other {
    id: Url,
    actor: ObjectId<DbActor>,
    #[serde(rename = "type")]
    kind: String,
}

#[async_trait::async_trait]
impl ActivityHandler for Other {
    type DataType = Arc<App>;
    type Error = Error;
    fn id(&self) -> &Url {
        &self.id
    }
    fn actor(&self) -> &Url {
        self.actor.inner()
    }
    async fn verify(&self, _: &Ctx) -> Result<(), Error> {
        Ok(())
    }
    async fn receive(self, _: &Ctx) -> Result<(), Error> {
        debug!("ignoring {} {}", self.kind, self.id);
        Ok(())
    }
}

async fn add_inbound(data: &Ctx, source: &str, ap: &str, entry: Inbound) -> Result<(), Error> {
    let at = Utc::now().timestamp();
    data.db
        .inbox_add(
            source,
            &fedlink_core::node::new_id(),
            ap,
            at,
            &serde_json::to_string(&entry)?,
        )
        .await?;
    data.inbox_changed.notify_one();
    Ok(())
}

// HTTP.

pub fn router() -> Router {
    // ActivityPub ids that have a page: a browser is sent there.
    let with_page = Router::new()
        .route("/users/:name", get(actor))
        .route("/users/:name/followers", get(followers))
        .route("/users/:name/posts/:id", get(note))
        .route_layer(middleware::from_fn(pages_for_browsers));
    Router::new()
        .merge(with_page)
        .route("/", get(crate::home::page))
        .route("/:user", get(crate::home::profile))
        .route("/:user/followers", get(crate::home::followers))
        .route("/:user/following", get(crate::home::following))
        .route("/:user/likes", get(crate::home::likes))
        .route("/:user/posts/:id", get(crate::home::post_page))
        .route("/api/preview/feed", get(crate::home::feed_api))
        .route("/api/preview/:user/posts", get(crate::home::posts_api))
        .route(
            "/api/preview/:user/followers",
            get(crate::home::followers_api),
        )
        .route(
            "/api/preview/:user/following",
            get(crate::home::following_api),
        )
        .route("/api/preview/:user/likes", get(crate::home::likes_api))
        .route("/.well-known/webfinger", get(webfinger))
        .route("/authorize_interaction", get(crate::home::interact))
        .route("/actor", get(instance))
        .route("/users/:name/inbox", post(inbox))
        .route("/inbox", post(inbox))
        .route("/users/:name/outbox", get(outbox))
        .route("/media/:ref", get(crate::media::serve))
}

/// Sends browsers from an ActivityPub id to its page (`/users/ada…` to
/// `/@ada…`), as Mastodon does; everyone else gets the JSON.
async fn pages_for_browsers(req: Request, next: Next) -> Response {
    let mut res = match page_path(req.headers(), req.uri().path()) {
        Some(page) => Redirect::to(&page).into_response(),
        None => next.run(req).await,
    };
    // A cache must not serve one kind of client the other's answer.
    res.headers_mut()
        .append(header::VARY, HeaderValue::from_static("accept"));
    res
}

/// The page for `path`, if the client asks for HTML and not for any JSON.
fn page_path(headers: &HeaderMap, path: &str) -> Option<String> {
    let accepts = |what: &str| {
        headers
            .get_all(header::ACCEPT)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| v.to_ascii_lowercase().contains(what))
    };
    if !accepts("text/html") || accepts("json") {
        return None;
    }
    path.strip_prefix("/users/").map(|rest| format!("/@{rest}"))
}

/// An enabled account (not an extracted contract's own row).
async fn enabled_source(data: &Ctx, name: &str) -> Result<db::Source, Error> {
    data.db
        .source(name)
        .await?
        .filter(|s| s.config.enabled && s.is_account())
        .ok_or_else(|| not_found(name))
}

/// The host a request was sent to, without a port (which only appears when
/// testing without a proxy), unless the bridge's domain has one.
pub fn request_host<'a>(headers: &'a HeaderMap, domain: &str) -> &'a str {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    match_host(domain, host)
}

/// The enabled account `user` on the host this request was sent to.
pub(crate) async fn requested(
    data: &Ctx,
    headers: &HeaderMap,
    user: &str,
) -> Result<db::Source, Error> {
    let host = request_host(headers, &data.domain);
    let name = account_name(&data.domain, user, host).ok_or_else(|| not_found(user))?;
    enabled_source(data, &name).await
}

#[derive(Deserialize)]
struct WebfingerQuery {
    resource: String,
}

async fn webfinger(Query(q): Query<WebfingerQuery>, data: Ctx) -> Result<Json<Webfinger>, Error> {
    if q.resource == format!("acct:{INSTANCE_USERNAME}@{}", data.domain) {
        return Ok(Json(build_webfinger_response(
            q.resource.clone(),
            data.instance.id.clone(),
        )));
    }
    let name = q
        .resource
        .strip_prefix("acct:")
        .and_then(|a| a.split_once('@'))
        .and_then(|(user, host)| account_name(&data.domain, user, host))
        .ok_or_else(|| not_found(&q.resource))?;
    let source = enabled_source(&data, &name).await?;
    let mut answer = build_webfinger_response(
        q.resource.clone(),
        actor_url(&data.domain, &source.config.name),
    );
    answer.links.push(subscribe_link(&data.domain, &name));
    Ok(Json(answer))
}

/// Where other servers send someone who wants to answer or follow from this
/// account (Mastodon's "sign in to continue" dialog): `home::interact`.
fn subscribe_link(domain: &str, name: &str) -> WebfingerLink {
    let host = account_host(domain, name).1;
    WebfingerLink {
        rel: Some("http://ostatus.org/schema/1.0/subscribe".into()),
        template: Some(format!(
            "{}://{host}/authorize_interaction?uri={{uri}}",
            scheme()
        )),
        ..Default::default()
    }
}

/// `GET /actor`: the bridge's own actor ([`instance_url`]).
async fn instance(data: Ctx) -> Result<FederationJson<Value>, Error> {
    let a = &data.instance;
    Ok(FederationJson(json!({
        "@context": [CONTEXT, "https://w3id.org/security/v1"],
        "type": "Application",
        "id": a.id,
        "preferredUsername": a.username,
        "name": a.name,
        "inbox": a.inbox,
        "endpoints": { "sharedInbox": a.inbox },
        "manuallyApprovesFollowers": true,
        "publicKey": a.public_key(),
    })))
}

async fn actor(
    Path(user): Path<String>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<FederationJson<Value>, Error> {
    let source = requested(&data, &headers, &user).await?;
    let mut person = serde_json::to_value(
        DbActor::local(&data.domain, &source)
            .into_json(&data)
            .await?,
    )?;
    person["@context"] = actor_context();
    Ok(FederationJson(person))
}

async fn inbox(data: Ctx, activity: ActivityData) -> Result<StatusCode, Error> {
    receive_activity::<Incoming, DbActor, Arc<App>>(activity, &data).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn outbox(
    Path(user): Path<String>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<FederationJson<Value>, Error> {
    let source = requested(&data, &headers, &user).await?;
    let (_, _, posts, _) = data.db.counts(&source.config.name).await?;
    Ok(FederationJson(collection(
        sub_url(&data.domain, &source.config.name, "outbox"),
        posts,
    )))
}

async fn followers(
    Path(user): Path<String>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<FederationJson<Value>, Error> {
    let source = requested(&data, &headers, &user).await?;
    let (followers, ..) = data.db.counts(&source.config.name).await?;
    Ok(FederationJson(collection(
        sub_url(&data.domain, &source.config.name, "followers"),
        followers,
    )))
}

/// Only the size; the members are not listed.
fn collection(id: Url, total: i64) -> Value {
    json!({ "@context": CONTEXT, "type": "OrderedCollection", "id": id, "totalItems": total, "orderedItems": [] })
}

async fn note(
    Path((user, id)): Path<(String, String)>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Response, Error> {
    let source = requested(&data, &headers, &user).await?;
    let ap_id = sub_url(&data.domain, &source.config.name, &format!("posts/{id}"));
    match data.db.post_by_ap_id(ap_id.as_str()).await? {
        Some((owner, p)) if owner == source.config.name && !p.deleted => {
            let mut note = note_json(&data.domain, &owner, &p);
            note["@context"] = json!(CONTEXT);
            Ok(FederationJson(note).into_response())
        }
        Some((owner, _)) if owner == source.config.name => Ok(StatusCode::GONE.into_response()),
        _ => Err(not_found(ap_id)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webfinger_names_the_interaction_page() {
        let link = subscribe_link("b.example", "ada.radica");
        assert_eq!(
            link.template.as_deref(),
            Some("https://radica.b.example/authorize_interaction?uri={uri}")
        );
    }

    #[test]
    fn browsers_get_pages() {
        let page = |accept: Option<&'static str>, path| {
            let mut h = HeaderMap::new();
            if let Some(a) = accept {
                h.insert(header::ACCEPT, HeaderValue::from_static(a));
            }
            page_path(&h, path)
        };
        let browser = Some("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8");
        assert_eq!(page(browser, "/users/ada").as_deref(), Some("/@ada"));
        assert_eq!(
            page(browser, "/users/ada/posts/1").as_deref(),
            Some("/@ada/posts/1")
        );
        for json in [
            None,
            Some("*/*"),
            Some("application/activity+json"),
            Some("application/ld+json; profile=\"https://www.w3.org/ns/activitystreams\""),
            // Mastodon's own fetches.
            Some("application/activity+json, application/ld+json, text/html;q=0.1"),
        ] {
            assert_eq!(page(json, "/users/ada"), None, "{json:?}");
        }
    }

    #[test]
    fn mention_tags_from_links() {
        let html = r#"<p><span class="h-card"><a href="https://r.b/@ada" class="u-url mention">@<span>ada</span></a></span> and <a href="https://x.org/">x</a></p>"#;
        assert_eq!(
            mention_tags(html),
            [json!({"type": "Mention", "href": "https://r.b/users/ada", "name": "@ada@r.b"})]
        );
    }

    #[test]
    fn local_urls() {
        let d = "bridge.example";
        assert_eq!(
            local_name(d, &actor_url(d, "blog")).as_deref(),
            Some("blog")
        );
        assert_eq!(
            local_name(d, &post_url(d, "blog", "urn:x")).as_deref(),
            Some("blog")
        );
        assert_eq!(local_name("other.example", &actor_url(d, "blog")), None);
        // Accounts of extracted contracts live on the source's subdomain.
        let alice = actor_url(d, "alice.room");
        assert_eq!(alice.as_str(), "https://room.bridge.example/users/alice");
        assert_eq!(local_name(d, &alice).as_deref(), Some("alice.room"));
        assert_eq!(handle(d, "alice.room"), "@alice@room.bridge.example");
        assert_eq!(account_name(d, "alice", "a.room.bridge.example"), None);
        assert_eq!(account_name(d, "alice", "evilbridge.example"), None);
        assert_eq!(post_url(d, "blog", "urn:x"), post_url(d, "blog", "urn:x"));
        assert_ne!(post_url(d, "blog", "urn:x"), post_url(d, "blog", "urn:y"));
    }

    #[test]
    fn outbox_urls_are_checked() {
        let d = "bridge.example";
        assert!(remote_url(d, "https://m.example/users/a/statuses/1").is_ok());
        for bad in [
            "http://m.example/n/1", // no TLS outside debug mode
            "ftp://m.example/n/1",
            "https://user:pw@m.example/n/1",
            "https://bridge.example/users/a/posts/x",
            "https://room.bridge.example/users/a",
            "not a url",
            "javascript:alert(1)",
        ] {
            assert!(remote_url(d, bad).is_err(), "{bad}");
        }
        assert!(remote_url(d, &format!("https://m.example/{}", "a".repeat(2100))).is_err());
        assert_eq!(
            follow_target(d, " alice@m.example ").unwrap(),
            "alice@m.example"
        );
        assert!(follow_target(d, "@alice@m.example").is_ok());
        assert!(follow_target(d, "https://m.example/users/alice").is_ok());
        for bad in [
            "alice",
            "@alice",
            "a b@m.example",
            "a@b@c",
            "x@bridge.example",
            "x@r.bridge.example",
            "<a>@m.example",
        ] {
            assert!(follow_target(d, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn domains_with_a_port() {
        // A test bridge on loopback: hosts keep their port.
        let d = "localhost:8180";
        assert_eq!(
            account_name(d, "ada", "localhost:8180").as_deref(),
            Some("ada")
        );
        assert_eq!(account_name(d, "ada", "localhost"), None);
        assert_eq!(
            account_name(d, "ada", "radica.localhost:8180").as_deref(),
            Some("ada.radica")
        );
        let url = Url::parse("http://localhost:8180/users/ada").unwrap();
        assert_eq!(local_name(d, &url).as_deref(), Some("ada"));
        // Without a port in the domain a request's port is ignored, as before.
        assert_eq!(
            account_name("b.example", "ada", "b.example:8080").as_deref(),
            Some("ada")
        );
        assert!(remote_url(d, "https://localhost:8180/users/x").is_err());
        assert!(remote_url(d, "https://localhost:8280/users/x").is_ok());
    }

    #[test]
    fn notes_carry_their_media() {
        let note: NoteIn = serde_json::from_value(json!({
            "id": "https://m.example/n/1",
            "type": "Note",
            "content": "<p>hi</p><script>x</script>",
            "published": "2026-12-13T10:00:00Z",
            "inReplyTo": "https://o.example/n/0",
            "to": "https://m.example/users/a/followers",
            "cc": [PUBLIC],
            "sensitive": true,
            "summary": "<b>spoiler</b> & more",
            "attachment": [
                {"type": "Document", "mediaType": "image/png", "url": "https://m.example/m.png", "name": "a <cat>"},
                {"type": "Document", "url": "javascript:alert(1)"},
                {"type": "Link", "href": "https://m.example/v.mp4"}
            ]
        }))
        .unwrap();
        assert!(note.is_public(), "unlisted counts");
        let author = DbActor {
            id: Url::parse("https://m.example/users/a").unwrap(),
            key: String::new(),
            username: "a".into(),
            group: false,
            handle: "@a@m.example".into(),
            name: None,
            summary: None,
            inbox: Url::parse("https://m.example/users/a/inbox").unwrap(),
            shared_inbox: None,
            public_key: String::new(),
            private_key: None,
            fetched_at: None,
            avatar: None,
            icon: media_url(&json!({"type": "Image", "url": "https://m.example/a.png"})),
            profile: Some("https://m.example/@a".into()),
            also_known_as: Vec::new(),
        };
        let Inbound::Note {
            content,
            in_reply_to,
            reply_to,
            sensitive,
            summary,
            attachments,
            actor,
            published,
            ..
        } = note.inbound(&author, None)
        else {
            panic!()
        };
        assert_eq!(published, Some(1_797_156_000));
        assert_eq!(actor.url.as_deref(), Some("https://m.example/@a"));
        assert_eq!(content, "<p>hi</p>");
        assert_eq!(in_reply_to.as_deref(), Some("https://o.example/n/0"));
        assert_eq!(reply_to, None);
        assert!(sensitive);
        assert_eq!(summary.as_deref(), Some("spoiler &amp; more"));
        assert_eq!(actor.avatar.as_deref(), Some("https://m.example/a.png"));
        assert_eq!(
            attachments,
            [
                fedlink_core::Attachment {
                    url: "https://m.example/m.png".into(),
                    media_type: Some("image/png".into()),
                    description: Some("a <cat>".into()),
                    contract: None,
                },
                fedlink_core::Attachment {
                    url: "https://m.example/v.mp4".into(),
                    media_type: None,
                    description: None,
                    contract: None,
                },
            ]
        );
        // A reply to one of ours names our post instead.
        let Inbound::Note {
            in_reply_to,
            reply_to,
            ..
        } = note.inbound(&author, Some("p1".into()))
        else {
            panic!()
        };
        assert_eq!((in_reply_to, reply_to.as_deref()), (None, Some("p1")));
        // An odd attachment value does not refuse the note.
        let odd: NoteIn = serde_json::from_value(json!({
            "id": "https://m.example/n/2", "type": "Note", "attachment": null
        }))
        .unwrap();
        assert!(odd.attachments().is_empty());
        assert!(!odd.is_public());
    }

    #[test]
    fn actors_name_their_aliases() {
        let person = |aka: Value| {
            serde_json::from_value::<Person>(json!({
                "type": "Person", "id": "https://m.example/users/a", "preferredUsername": "a",
                "inbox": "https://m.example/users/a/inbox",
                "publicKey": {"id": "https://m.example/users/a#main-key",
                    "owner": "https://m.example/users/a", "publicKeyPem": "k"},
                "alsoKnownAs": aka,
            }))
            .unwrap()
        };
        let old = Url::parse("https://o.example/users/a").unwrap();
        for aka in [json!(old), json!([old, 5]), json!([{"id": old}])] {
            assert_eq!(
                aliases(&person(aka).also_known_as.unwrap()),
                std::slice::from_ref(&old)
            );
        }
        assert!(aliases(&person(json!("not a url")).also_known_as.unwrap()).is_empty());
    }

    #[test]
    fn incoming_kinds() {
        let parse = |v: Value| serde_json::from_value::<Incoming>(v).unwrap();
        let actor = "https://r.example/u/a";
        assert!(matches!(
            parse(
                json!({"id":"https://r.example/1","type":"Follow","actor":actor,"object":"https://b/users/x"})
            ),
            Incoming::Follow(_)
        ));
        assert!(matches!(
            parse(
                json!({"id":"https://r.example/2","type":"Create","actor":actor,
                "object":{"id":"https://r.example/n","type":"Note","content":"<p>hi</p>","to":PUBLIC}})
            ),
            Incoming::Create(_)
        ));
        assert!(matches!(
            parse(
                json!({"id":"https://r.example/3","type":"Update","actor":actor,
                "object":{"id":"https://r.example/u/a","type":"Person"}})
            ),
            Incoming::Update(_)
        ));
        assert!(matches!(
            parse(
                json!({"id":"https://r.example/4","type":"Like","actor":actor,"object":"https://b/p"})
            ),
            Incoming::Like(_)
        ));
        assert!(matches!(
            parse(
                json!({"id":"https://r.example/5","type":"Move","actor":actor,"object":actor,
                "target":"https://n.example/u/a"})
            ),
            Incoming::Move(_)
        ));
        assert!(matches!(
            parse(
                json!({"id":"https://r.example/6","type":"Block","actor":actor,"object":"https://b/u"})
            ),
            Incoming::Other(_)
        ));
    }
}
