//! The background work: reading sources from Freenet and publishing inboxes to it.
//!
//! Sources are synced when the node reports a change of a site, outbox or
//! extracted contract ([`watch`]), when the admin asks, and every `poll_secs`
//! as a fallback.
//!
//! ponytail: any change syncs every source; sync just the changed one if
//! there are many sources.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use activitypub_federation::fetch::object_id::ObjectId;
use activitypub_federation::fetch::webfinger::webfinger_resolve_actor;
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use fedlink_core::{Command, Inbound, Log, OUTBOX, inbox_name, params, parse_key};
use freenet_stdlib::prelude::ContractInstanceId;
use tracing::{debug, info, warn};

use crate::ap::{self, DbActor};
use crate::{App, Ctx, db, extract, portal};

pub async fn run(
    federation: activitypub_federation::config::FederationConfig<Arc<App>>,
    every: Duration,
) {
    // The first round, and each timed one, syncs every source.
    let mut timed = true;
    loop {
        // Fresh each round: a request's fetch counter (activitypub_federation's
        // `http_fetch_limit`) would otherwise run out after a few follows.
        let data = federation.to_request_data();
        let changed = std::mem::take(&mut *data.changed.lock().expect("not poisoned"));
        let all = timed || changed.is_empty() || changed.contains("*");
        match data.db.sources().await {
            Ok(sources) => {
                // Accounts made for extracted contracts sync with their
                // source; a claimed one also reads its owner's outboxes.
                for s in sources
                    .into_iter()
                    .filter(|s| s.config.enabled && (s.parent.is_none() || is_claimed(s)))
                {
                    // Woken by changes: only the sources reading a changed contract.
                    if !all {
                        match source_ids(&data, &s).await {
                            Ok(ids) if !ids.iter().any(|id| changed.contains(&id.to_string())) => {
                                continue;
                            }
                            Ok(_) => {}
                            Err(e) => warn!(source = %s.config.name, "its contracts: {e:#}"),
                        }
                    }
                    let result = if s.parent.is_some() {
                        sync_claimed(&data, &s).await
                    } else if s.is_extracted() {
                        extract::sync(&data, &s).await
                    } else {
                        sync_source(&data, &s).await
                    };
                    if let Err(e) = &result {
                        warn!(source = %s.config.name, "sync failed: {e:#}");
                    }
                    let error = result.err().map(|e| format!("{e:#}"));
                    if let Err(e) = data
                        .db
                        .set_sync_result(&s.config.name, Utc::now().timestamp(), error.as_deref())
                        .await
                    {
                        warn!("recording sync result: {e:#}");
                    }
                }
            }
            Err(e) => warn!("listing sources: {e:#}"),
        }
        // Now and then: the images nothing names any more.
        if timed {
            match crate::media::prune(&data.db).await {
                Ok(0) => {}
                Ok(n) => info!(removed = n, "unused media dropped"),
                Err(e) => warn!("dropping unused media: {e:#}"),
            }
        }
        if data.portal.is_some() {
            // Post and follower counts may have moved: devices hear of it.
            data.inbox_changed.notify_one();
        }
        timed = tokio::select! {
            _ = tokio::time::sleep(every) => true,
            _ = data.sync_now.notified() => false,
        };
    }
}

const RECONNECT: Duration = Duration::from_secs(10);

/// Subscribes to every enabled source's site and outbox and wakes the sync
/// loop when one changes. Contracts the node refuses (an outbox nobody wrote
/// yet) are left to polling and retried every `retry`.
///
/// ponytail: a node that is down is retried every `RECONNECT`, without backoff.
pub async fn watch(app: Arc<App>, retry: Duration) {
    loop {
        let ids = match watched(&app).await {
            Ok(ids) => ids,
            Err(e) => {
                warn!("listing sources to watch: {e:#}");
                tokio::time::sleep(retry).await;
                continue;
            }
        };
        if ids.is_empty() {
            app.sources_changed.notified().await;
            continue;
        }
        let (mut sub, refused) = match app.node.subscribe(&ids).await {
            Ok(s) => s,
            Err(e) => {
                warn!("subscribing: {e}; retrying in {RECONNECT:?}");
                tokio::select! {
                    _ = tokio::time::sleep(RECONNECT) => {}
                    _ = app.sources_changed.notified() => {}
                }
                continue;
            }
        };
        for (id, why) in &refused {
            warn!(%id, "not subscribed ({why}); polled instead");
        }
        info!(contracts = ids.len() - refused.len(), "subscribed");
        // Catch up on what changed while not subscribed.
        app.sync_all();
        let resubscribe = async {
            if refused.is_empty() {
                std::future::pending().await
            } else {
                tokio::time::sleep(retry).await
            }
        };
        tokio::pin!(resubscribe);
        loop {
            tokio::select! {
                changed = sub.changed() => match changed {
                    Ok(id) => {
                        debug!(%id, "changed");
                        app.contract_changed(&id.to_string());
                    }
                    Err(e) => {
                        warn!("{e}; resubscribing");
                        tokio::time::sleep(RECONNECT).await;
                        break;
                    }
                },
                _ = app.sources_changed.notified() => break,
                _ = &mut resubscribe => break,
            }
        }
    }
}

/// Sites, outboxes and extracted contracts of the enabled sources.
async fn watched(app: &App) -> Result<Vec<ContractInstanceId>> {
    let mut ids = Vec::new();
    for s in app.db.sources().await? {
        if s.config.enabled {
            ids.extend(source_ids(app, &s).await?);
        }
    }
    if app.portal.is_some() {
        ids.extend(portal::watched(app).await?);
    }
    Ok(ids)
}

/// The contracts a source reads: its site, contract or outbox, a Radica
/// log's mirrored feeds and its post edits, and what the owner's devices write in the portal.
async fn source_ids(app: &App, s: &db::Source) -> Result<Vec<ContractInstanceId>> {
    let mut ids = Vec::new();
    for id in [&s.config.site, &s.config.contract].into_iter().flatten() {
        ids.push(ContractInstanceId::from_str(id).map_err(|e| anyhow!("contract id {id}: {e}"))?);
    }
    if let Some(owner) = &s.config.owner_key {
        ids.push(*fedlink_core::contract_key(&parse_key(owner)?, OUTBOX).id());
    }
    if s.kind() == Some(clover_extract::kinds::RADICA_LOG) {
        let app_path = extract::radica_app_path(app, &s.config.name).await?;
        let edits = clover_extract::radica::post_edits_id_in(&app_path);
        ids.push(
            ContractInstanceId::from_str(&edits)
                .map_err(|e| anyhow!("Radica edits {edits}: {e}"))?,
        );
        for a in app.db.accounts(&s.config.name).await? {
            if let Some(id) = a
                .author
                .as_deref()
                .and_then(|a| clover_extract::radica::feed_id_in(&app_path, a))
            {
                ids.push(
                    ContractInstanceId::from_str(&id)
                        .map_err(|e| anyhow!("Radica feed {id}: {e}"))?,
                );
            }
        }
    }
    if let Some(persona) = device_outboxes_of(s) {
        let shard = fedlink_core::portal::portal_outbox_name(&s.config.name);
        for (app_key, _) in app.db.devices(persona).await? {
            ids.push(*fedlink_core::contract_key(&parse_key(&app_key)?, &shard).id());
        }
    }
    Ok(ids)
}

/// An author account of an extracted contract that a persona claimed.
pub fn is_claimed(s: &db::Source) -> bool {
    s.parent.is_some() && s.author.is_some() && s.persona.is_some() && !s.disabled
}

/// The persona whose devices' outboxes `s` reads: an account made with a
/// portal source, or a claimed one.
fn device_outboxes_of(s: &db::Source) -> Option<&str> {
    match &s.persona {
        Some(p) if s.config.portal_outbox || is_claimed(s) => Some(p),
        _ => None,
    }
}

/// Prefix of the posts a claimed account's devices write: kept apart from
/// the contract's posts, which the contract's sync retracts when they vanish.
pub const CLAIMED_POST_PREFIX: &str = "fedlink-outbox:";

/// Follows and unfollows an account may carry out a day.
pub const FOLLOWS_PER_DAY: i64 = 100;
/// Most accounts one account may follow.
pub const MAX_FOLLOWING: i64 = 2000;
/// Likes and unlikes an account may send a day.
pub const LIKES_PER_DAY: i64 = 500;

/// Where fediverse readers open Freenet pages: a public gateway, as they
/// have no node of their own.
pub const GATEWAY: &str = "https://try.freenet.org";

/// `text` with links into a local node (`localhost:7509`, `127.0.0.1:7509`)
/// pointing at [`GATEWAY`] instead.
pub fn public_links(text: &str) -> String {
    [
        "http://localhost:7509",
        "http://127.0.0.1:7509",
        "https://localhost:7509",
        "https://127.0.0.1:7509",
    ]
    .iter()
    .fold(text.to_owned(), |t, local| t.replace(local, GATEWAY))
}

/// A post a source wants published.
pub struct Wanted {
    pub post: String,
    pub content: String,
    pub url: Option<String>,
    pub in_reply_to: Option<String>,
    pub published: i64,
    pub sensitive: bool,
    /// Media contract ids and `data:` image URIs (see `crate::media`).
    pub attachments: Vec<String>,
    /// The post this one quotes, by ActivityPub id.
    pub quote: Option<String>,
}

/// Publish what is new, changed or retracted in one source; carry out its commands.
/// Problems are collected so one bad part does not block the rest.
async fn sync_source(data: &Ctx, s: &db::Source) -> Result<()> {
    let actor = DbActor::local(&data.domain, s);
    let mut wanted = Vec::new();
    let mut retracted = Vec::new();
    let mut problems = Vec::new();

    if let (Some(site), Some(path)) = (&s.config.site, &s.config.feed_path) {
        match site_posts(data, site, path).await {
            Ok(posts) => wanted.extend(posts.into_iter().map(|p| Wanted {
                post: p.id,
                content: p.content,
                url: p.url,
                in_reply_to: None,
                published: p.published,
                sensitive: false,
                attachments: Vec::new(),
                quote: None,
            })),
            Err(e) => problems.push(format!("site: {e:#}")),
        }
    }

    // Outboxes: the owner key's, and what the persona's devices write in the
    // portal (ids prefixed by the device, so two devices' entries differ).
    let mut outboxes: Vec<(String, Result<Log<Command>>)> = Vec::new();
    if let Some(owner) = &s.config.owner_key {
        outboxes.push((String::new(), outbox(data, owner).await));
    }
    outboxes.extend(device_outboxes(data, s, "").await?);
    let asked = carry_out(data, s, &actor, outboxes, false).await?;
    wanted.extend(asked.wanted);
    retracted.extend(asked.retracted);
    problems.extend(asked.problems);

    for w in wanted.into_iter().filter(|w| !retracted.contains(&w.post)) {
        if let Err(e) = publish(data, &actor, w).await {
            problems.push(format!("publishing: {e:#}"));
        }
    }
    for post in retracted {
        retract(data, &actor, &post).await?;
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(problems.join("; ")))
    }
}

/// A claimed account: what its owner's devices write for it. Its posts come
/// from its contract (`extract::sync`), so only replies are taken here.
async fn sync_claimed(data: &Ctx, s: &db::Source) -> Result<()> {
    let actor = DbActor::local(&data.domain, s);
    let outboxes = device_outboxes(data, s, CLAIMED_POST_PREFIX).await?;
    let asked = carry_out(data, s, &actor, outboxes, true).await?;
    let mut problems = asked.problems;
    for w in asked
        .wanted
        .into_iter()
        .filter(|w| !asked.retracted.contains(&w.post))
    {
        if let Err(e) = publish(data, &actor, w).await {
            problems.push(format!("publishing: {e:#}"));
        }
    }
    for post in asked.retracted {
        retract(data, &actor, &post).await?;
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(problems.join("; ")))
    }
}

/// The outboxes the persona's devices write for `s`, each with the prefix
/// its entries' ids get (`prefix`, then the device).
async fn device_outboxes(
    data: &Ctx,
    s: &db::Source,
    prefix: &str,
) -> Result<Vec<(String, Result<Log<Command>>)>> {
    let mut out = Vec::new();
    let Some(persona) = device_outboxes_of(s) else {
        return Ok(out);
    };
    let shard = fedlink_core::portal::portal_outbox_name(&s.config.name);
    for (app_key, _) in data.db.devices(persona).await? {
        let log = match parse_key(&app_key) {
            Ok(k) => data
                .node
                .read_log::<Command>(&k, &shard)
                .await
                .map(|l| l.1)
                .map_err(Into::into),
            Err(e) => Err(e.into()),
        };
        out.push((
            format!("{prefix}{}:", &app_key[..8.min(app_key.len())]),
            log,
        ));
    }
    Ok(out)
}

/// What an account's outboxes ask for: posts to publish, posts to retract,
/// and what went wrong. Follows and likes are carried out here.
#[derive(Default)]
struct Asked {
    wanted: Vec<Wanted>,
    retracted: Vec<String>,
    problems: Vec<String>,
}

/// Reads the commands of `outboxes` (prefix, log) for account `s`.
/// `claimed`: posts must be replies (the account's posts are its contract's).
async fn carry_out(
    data: &Ctx,
    s: &db::Source,
    actor: &DbActor,
    outboxes: Vec<(String, Result<Log<Command>>)>,
    claimed: bool,
) -> Result<Asked> {
    let name = &s.config.name;
    let mut asked = Asked::default();
    for (prefix, log) in outboxes {
        let log = match log {
            Ok(log) => log,
            Err(e) => {
                asked.problems.push(format!("outbox: {e:#}"));
                continue;
            }
        };
        for entry in log.entries {
            // Each command may fetch a few objects: its own fetch budget.
            let data = &data.reset_request_count();
            let id = format!("{prefix}{}", entry.id);
            let undo = matches!(
                entry.item,
                Command::Unfollow { .. } | Command::Unlike { .. }
            );
            match entry.item {
                Command::Post {
                    content,
                    in_reply_to,
                } => {
                    if claimed && in_reply_to.is_none() {
                        asked.problems.push(format!(
                            "post {}: a claimed account posts from its contract; only replies here",
                            entry.id
                        ));
                        continue;
                    }
                    match reply_content(data, name, &id, content, in_reply_to.as_deref()).await {
                        Ok(content) => asked.wanted.push(Wanted {
                            post: id,
                            content,
                            url: None,
                            in_reply_to,
                            published: entry.at as i64,
                            sensitive: false,
                            attachments: Vec::new(),
                            quote: None,
                        }),
                        Err(e) => asked.problems.push(format!("reply {}: {e:#}", entry.id)),
                    }
                }
                Command::Delete { post } => asked.retracted.push(format!("{prefix}{post}")),
                Command::Follow { actor: target } | Command::Unfollow { actor: target } => {
                    if data.db.command_done(name, &id).await? {
                        continue;
                    }
                    let target = match ap::follow_target(&data.domain, &target) {
                        Ok(t) => t,
                        Err(e) => {
                            // Never valid: reported once, not retried.
                            asked.problems.push(e);
                            data.db
                                .mark_command_done(name, &id, "invalid", now())
                                .await?;
                            continue;
                        }
                    };
                    if let Some(why) = follow_limit(data, name, undo).await? {
                        asked.problems.push(format!("(un)follow {target}: {why}"));
                        continue;
                    }
                    // A failed (un)follow is retried on the next sync.
                    match follow(data, actor, &target, undo).await {
                        Ok(()) => {
                            data.db
                                .mark_command_done(name, &id, "follow", now())
                                .await?
                        }
                        Err(e) => asked.problems.push(format!("(un)follow {target}: {e:#}")),
                    }
                }
                Command::Like { object } | Command::Unlike { object } => {
                    if data.db.command_done(name, &id).await? {
                        continue;
                    }
                    let object = match ap::remote_url(&data.domain, &object) {
                        Ok(u) => u,
                        Err(e) => {
                            asked.problems.push(format!("like: {e}"));
                            data.db
                                .mark_command_done(name, &id, "invalid", now())
                                .await?;
                            continue;
                        }
                    };
                    let since = now() - 86_400;
                    if data.db.commands_since(name, "like", since).await? >= LIKES_PER_DAY {
                        asked.problems.push(format!(
                            "like {object}: {LIKES_PER_DAY} likes a day at most; retried later"
                        ));
                        continue;
                    }
                    match like(data, actor, &object, undo).await {
                        Ok(()) => data.db.mark_command_done(name, &id, "like", now()).await?,
                        Err(e) => asked.problems.push(format!("like {object}: {e:#}")),
                    }
                }
            }
        }
    }
    Ok(asked)
}

fn now() -> i64 {
    Utc::now().timestamp()
}

/// Why `name` may not (un)follow now, if it may not: [`FOLLOWS_PER_DAY`],
/// and [`MAX_FOLLOWING`] for a follow.
async fn follow_limit(data: &Ctx, name: &str, undo: bool) -> Result<Option<String>> {
    if data
        .db
        .commands_since(name, "follow", now() - 86_400)
        .await?
        >= FOLLOWS_PER_DAY
    {
        return Ok(Some(format!(
            "{FOLLOWS_PER_DAY} follows a day at most; retried later"
        )));
    }
    if !undo && data.db.counts(name).await?.1 >= MAX_FOLLOWING {
        return Ok(Some(format!(
            "{MAX_FOLLOWING} followed accounts at most; unfollow some first"
        )));
    }
    Ok(None)
}

/// The HTML an outbox post `id` publishes: as written, or, for a reply to
/// another server's post not published yet, after a mention of that post's
/// author (who then hears of it, as with any reply on the fediverse).
/// Published replies keep what they went out with.
async fn reply_content(
    data: &Ctx,
    name: &str,
    id: &str,
    content: String,
    in_reply_to: Option<&str>,
) -> Result<String> {
    let Some(parent) = in_reply_to else {
        return Ok(content);
    };
    let parent = url::Url::parse(parent).map_err(|e| anyhow!("{parent}: not a URL ({e})"))?;
    if ap::local_name(&data.domain, &parent).is_some() {
        return Ok(content);
    }
    let parent = ap::remote_url(&data.domain, parent.as_str()).map_err(|e| anyhow!(e))?;
    if let Some(p) = data.db.post(name, id).await?
        && !p.deleted
    {
        return Ok(p.content);
    }
    let author = ap::note_author(data, &parent).await?;
    Ok(mention(&author.handle, author.id.scheme(), &content))
}

/// `content` after a mention of `handle` (`@user@host`, on a server
/// speaking `scheme`), unless it has one.
fn mention(handle: &str, scheme: &str, content: &str) -> String {
    let Some((user, host)) = handle.trim_start_matches('@').split_once('@') else {
        return content.to_owned();
    };
    // As Mastodon writes them, so `ap::mention_tags` tags it.
    let link = format!("{scheme}://{host}/@{user}");
    if content.contains(&format!("\"{link}\"")) {
        return content.to_owned();
    }
    let user = fedlink_core::portal::escape_text(user);
    let span = format!(
        r#"<span class="h-card"><a href="{link}" class="u-url mention">@<span>{user}</span></a></span> "#
    );
    match content.strip_prefix("<p>") {
        Some(rest) => format!("<p>{span}{rest}"),
        None => format!("<p>{span}</p>{content}"),
    }
}

/// `from` likes remote post `object`, or takes its like back.
async fn like(data: &Ctx, from: &DbActor, object: &url::Url, undo: bool) -> Result<()> {
    let author = ap::note_author(data, object).await?;
    ap::send_like(data, from, object, &author, undo).await?;
    if undo {
        data.db.remove_like(&from.key, object.as_str()).await?;
    } else {
        data.db.add_like(&from.key, object.as_str(), now()).await?;
    }
    Ok(())
}

async fn site_posts(data: &Ctx, site: &str, path: &str) -> Result<Vec<fedlink_extract::FeedPost>> {
    let id = ContractInstanceId::from_str(site).map_err(|e| anyhow!("site id {site}: {e}"))?;
    let state = data
        .node
        .get(id)
        .await?
        .with_context(|| format!("site {site} is not on the network"))?;
    let mut posts = fedlink_extract::parse_feed(&fedlink_extract::file_in_website(&state, path)?)?;
    // Relative links point into the site: make them links the gateway opens.
    let base = url::Url::parse(&format!("{GATEWAY}/v1/contract/web/{site}/"))?;
    for p in &mut posts {
        p.url = p
            .url
            .take()
            .and_then(|u| base.join(&u).ok())
            .map(String::from);
    }
    Ok(posts)
}

async fn outbox(data: &Ctx, owner: &str) -> Result<Log<Command>> {
    let owner = parse_key(owner)?;
    Ok(data.node.read_log::<Command>(&owner, OUTBOX).await?.1)
}

/// Delete one of `actor`'s posts, if it is live.
pub async fn retract(data: &Ctx, actor: &DbActor, post: &str) -> Result<()> {
    let name = &actor.key;
    if let Some(mut p) = data.db.post(name, post).await?
        && !p.deleted
    {
        p.deleted = true;
        data.db.upsert_post(name, &p).await?;
        ap::send_post(data, actor, "Delete", &p).await?;
        info!(source = %name, post, "retracted");
    }
    Ok(())
}

/// Create or update a post. Returns it when it was created.
pub async fn publish(data: &Ctx, actor: &DbActor, w: Wanted) -> Result<Option<db::Post>> {
    let name = &actor.key;
    let existing = data.db.post(name, &w.post).await?;
    let ap_id = match &existing {
        // Kept, even when it was posted again under another id.
        Some(old) if !old.deleted => old.ap_id.clone(),
        // Withdrawn and wanted again (an account turned back on): a new id, as
        // servers keep a tombstone for the old one and refuse it.
        Some(_) => ap::post_url(
            &data.domain,
            name,
            &format!("{}#{}", w.post, Utc::now().timestamp_millis()),
        )
        .to_string(),
        None => ap::post_url(&data.domain, name, &w.post).to_string(),
    };
    let mut post = db::Post {
        ap_id,
        post: w.post,
        content: public_links(&w.content),
        url: w.url.as_deref().map(public_links),
        in_reply_to: w.in_reply_to,
        published: w.published,
        updated: None,
        deleted: false,
        sensitive: w.sensitive,
        attachments: w
            .attachments
            .iter()
            .filter_map(|a| crate::media::ref_of(a))
            .collect(),
        quote: w.quote,
    };
    let kind = match &existing {
        None => "Create",
        Some(old) if old.deleted => "Create",
        Some(old)
            if old.content == post.content
                && old.in_reply_to == post.in_reply_to
                && old.url == post.url
                && old.sensitive == post.sensitive
                && old.attachments == post.attachments
                && old.quote == post.quote =>
        {
            return Ok(None);
        }
        Some(_) => {
            post.updated = Some(Utc::now().timestamp());
            "Update"
        }
    };
    crate::media::add_all(&data.db, &w.attachments).await?;
    data.db.upsert_post(name, &post).await?;
    ap::send_post(data, actor, kind, &post).await?;
    info!(source = %name, post = %post.post, "{kind}");
    Ok((kind == "Create").then_some(post))
}

/// `user@host`, `@user@host` or an actor URL.
async fn resolve(data: &Ctx, target: &str) -> Result<DbActor> {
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

async fn follow(data: &Ctx, from: &DbActor, target: &str, undo: bool) -> Result<()> {
    let target = resolve(data, target).await?;
    ap::send_follow(data, from, &target, undo).await?;
    if undo {
        data.db
            .remove_following(&from.key, target.id.as_str())
            .await
    } else {
        data.db.add_following(&from.key, target.id.as_str()).await
    }
}

/// Writes every out-of-date inbox shard, whenever an inbox changes.
pub async fn publish_inboxes(app: Arc<App>) {
    loop {
        if let Err(e) = publish_dirty(&app).await {
            warn!("publishing inboxes: {e:#}");
        }
        if app.portal.is_some()
            && let Err(e) = portal::refresh_responses(&app).await
        {
            warn!("publishing portal responses: {e:#}");
        }
        tokio::select! {
            // Also retries after a failure.
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            _ = app.inbox_changed.notified() => {}
        }
    }
}

async fn publish_dirty(app: &App) -> Result<()> {
    for (name, last_version, change) in app.db.dirty_inboxes().await? {
        let mut log = Log::<Inbound>::default();
        for (id, at, entry) in app.db.inbox_entries(&name).await? {
            log.entries.push(fedlink_core::Entry {
                id,
                at: at as u64,
                item: serde_json::from_str(&entry)?,
            });
        }
        // Milliseconds, so a bridge whose database was reset still writes newer versions.
        let version = (Utc::now().timestamp_millis()).max(last_version + 1);
        let shard = inbox_name(&name);
        let state = fedlink_core::write(&log, &app.inbox_key, &shard, version as u64)?;
        app.node
            .put(
                fedlink_core::CONTRACT_WASM,
                params(&app.inbox_key.verifying_key(), &shard),
                state,
            )
            .await?;
        app.db.inbox_written(&name, version, change).await?;
        info!(source = %name, entries = log.entries.len(), "inbox published");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn replies_mention_their_author() {
        let m = super::mention("@alice@m.example", "https", "<p>Hi there</p>");
        assert_eq!(
            m,
            r#"<p><span class="h-card"><a href="https://m.example/@alice" class="u-url mention">@<span>alice</span></a></span> Hi there</p>"#
        );
        assert_eq!(
            crate::ap::mention_tags(&m),
            [
                serde_json::json!({"type": "Mention", "href": "https://m.example/users/alice", "name": "@alice@m.example"})
            ]
        );
        assert_eq!(super::mention("@alice@m.example", "https", &m), m, "once");
        assert!(super::mention("@a@m.example", "https", "plain").ends_with("</p>plain"));
    }

    #[test]
    fn local_links_go_to_the_gateway() {
        assert_eq!(
            super::public_links(
                r#"<a href="http://127.0.0.1:7509/v1/contract/web/X/">x</a> http://localhost:7509/v1/a"#
            ),
            r#"<a href="https://try.freenet.org/v1/contract/web/X/">x</a> https://try.freenet.org/v1/a"#
        );
    }
}
