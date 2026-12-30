//! Extracted contracts: any Freenet contract clover-extract can read (River
//! rooms, Freebird and Radica feeds, Calliope boards, websites, …) becomes
//! accounts.
//!
//! * A single-author contract (a feed, a profile, a website) is one account,
//!   `@source@domain`, posting everything.
//! * A multi-user index ([`is_index`]: a room, a board or thread, a
//!   directory) gets its own subdomain: each author posts as
//!   `@slug@source.domain`, and the group account `@source@source.domain`
//!   boosts every post and posts what has no author.
//!
//! Profile docs name the authors and are not posted. Docs their authors opted
//! out of indexing (`noindex`) are not bridged either.
//!
//! A Radica log (the `directory` every persona greets) fans out: the bridge
//! reads the feed of each author in it, and of everyone commenting there, so
//! all of Radica becomes one subdomain. Comments are replies to their post;
//! images and avatars are served from `/media` (see `crate::media`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use std::time::{Duration, Instant};

use activitypub_federation::http_signatures::generate_actor_keypair;
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use clover_extract::classify::{Kind, Resolved, classify};
use clover_extract::{Doc, DocKind, kinds, river};
use freenet_stdlib::prelude::ContractInstanceId;
use tracing::{info, warn};

use crate::ap::{self, DbActor};
use crate::sync::{Wanted, publish, retract};
use crate::{App, Ctx, db};

pub use fedlink_extract::{is_index, is_user_allowed};

/// How long a Radica feed the network did not deliver is left out.
const MISS_RETRY: Duration = Duration::from_secs(3600);
/// How long a Radica feed read is used before reading it again; a change the
/// node reports drops it at once (`App::contract_changed`). The fallback for
/// feeds the node would not subscribe to.
const FEED_REFRESH: Duration = Duration::from_secs(3600);

/// Every kind an extracted contract can be read as, for the admin UI.
pub fn kinds() -> Vec<String> {
    fedlink_extract::kinds()
}

/// What an extracted source's contract holds.
pub struct Read {
    pub kind: String,
    pub docs: Vec<Doc>,
    /// Not retracted though missing from `docs`: item keys, and parts not
    /// read this time (Radica feeds) with every item key they prefix.
    pub unread: HashSet<String>,
}

/// The docs of an extracted source's contract, and the kind read.
pub async fn docs(app: &App, s: &db::Source) -> Result<Read> {
    let name = &s.config.name;
    let contract = s
        .config
        .contract
        .as_deref()
        .context("not an extracted source")?;
    let id = ContractInstanceId::from_str(contract)
        .map_err(|e| anyhow!("contract id {contract}: {e}"))?;
    let (state, params, code_hash) = app
        .node
        .get_contract(id)
        .await?
        .with_context(|| format!("contract {contract} is not on the network"))?;
    let kind = match &s.config.kind {
        Some(k) => k.clone(),
        None => detect(app, contract, &code_hash, &state).await?,
    };
    if s.detected_kind.as_deref() != Some(kind.as_str()) {
        app.db.set_detected_kind(name, &kind).await?;
    }
    if kind == kinds::UNKNOWN {
        bail!("cannot tell what kind of contract {contract} is: pick its kind");
    }
    if kind == kinds::RADICA_LOG {
        // The Radica build the log belongs to (a testnet's has its own path).
        let app_path = clover_extract::radica::app_path_of_log(&params)
            .unwrap_or(clover_extract::radica::APP_PATH);
        let setting = radica_app_path_setting(name);
        if app.db.setting(&setting).await?.as_deref() != Some(app_path) {
            app.db.set_setting(&setting, app_path).await?;
            app.sources_changed.notify_one();
        }
        let (docs, unread) = radica_docs(app, name, &state, app_path).await?;
        return Ok(Read { kind, docs, unread });
    }
    let docs = clover_extract::read::read(&kind, contract, &code_hash, &state, &params)?;
    Ok(Read {
        kind,
        docs,
        unread: HashSet::new(),
    })
}

/// Where the app path of a Radica log source's build is kept (`radica_docs`).
pub fn radica_app_path_setting(source: &str) -> String {
    format!("radica_app_path:{source}")
}

/// The app path of the Radica build a Radica log source reads: the published
/// Radica's until the log was read.
pub async fn radica_app_path(app: &App, source: &str) -> Result<String> {
    Ok(app
        .db
        .setting(&radica_app_path_setting(source))
        .await?
        .unwrap_or_else(|| clover_extract::radica::APP_PATH.to_owned()))
}

/// One Radica feed's state, read from the network and kept in the cache;
/// `None` when it cannot be (then skipped for [`MISS_RETRY`]).
async fn read_feed(app: &App, feed: &str) -> Option<Vec<u8>> {
    let missed = app
        .feed_misses
        .lock()
        .expect("not poisoned")
        .get(feed)
        .copied();
    if missed.is_some_and(|at| at.elapsed() < MISS_RETRY) {
        return None;
    }
    let read = async {
        let id = ContractInstanceId::from_str(feed).map_err(|e| anyhow!("{feed}: {e}"))?;
        anyhow::Ok(app.node.get(id).await?)
    };
    match read.await {
        Ok(Some(state)) => {
            app.feed_misses.lock().expect("not poisoned").remove(feed);
            app.feed_cache
                .lock()
                .expect("not poisoned")
                .insert(feed.to_owned(), (Instant::now(), state.clone()));
            Some(state)
        }
        outcome => {
            match outcome {
                Err(e) => warn!(feed, "Radica feed not read: {e:#}"),
                _ => info!(feed, "Radica feed not on the network"),
            }
            app.feed_misses
                .lock()
                .expect("not poisoned")
                .insert(feed.to_owned(), Instant::now());
            None
        }
    }
}

/// A Radica feed's state: the cached read while [`FEED_REFRESH`] lasts, else read anew.
async fn cached_feed(app: &App, feed: &str) -> Option<Vec<u8>> {
    let cached = app
        .feed_cache
        .lock()
        .expect("not poisoned")
        .get(feed)
        .filter(|(at, _)| at.elapsed() < FEED_REFRESH)
        .map(|(_, d)| d.clone());
    match cached {
        Some(s) => Some(s),
        None => read_feed(app, feed).await,
    }
}

/// The posts a Radica feed's owner deleted.
#[derive(serde::Deserialize)]
struct Deletions {
    #[serde(default)]
    deleted: HashMap<String, serde::de::IgnoredAny>,
}

/// A Radica feed as read: whose it is and the posts deleted from it.
struct FeedRead {
    owner: String,
    deleted: HashSet<String>,
}

/// Whether a published Radica item (`<feed>/post/<id>`, `<feed>/comment/<post id>/…`)
/// that `author` wrote is withdrawn, now that its feed no longer holds it.
///
/// Missing is not deleted: Radica's contracts have no way to delete a comment, and
/// mark a deleted post for good, but a new contract build refuses what older ones
/// took (feed v5: comments signed before v3), so such items are not carried over.
fn withdrawn(
    item: &str,
    author: &str,
    feeds: &HashMap<String, FeedRead>,
    opted_out: &HashSet<String>,
) -> bool {
    let mut parts = item.splitn(4, '/');
    let Some(feed) = parts.next().and_then(|f| feeds.get(f)) else {
        return false;
    };
    opted_out.contains(author)
        || opted_out.contains(&feed.owner)
        || parts.nth(1).is_some_and(|id| feed.deleted.contains(id))
}

/// Every feed of a Radica log's authors, and of the authors of what those
/// feeds hold (commenters), until no new author shows up. Item keys are
/// prefixed with the author's stable v3 feed id (`item_key_feed_id_in`),
/// because post ids are only unique within a feed, so bridged Mastodon posts
/// outlast contract re-keys; reads try the current build (v5) first and fall
/// back to the previous build (v4) for personas not carried forward yet.
///
/// The authors `source` has accounts for are read too: a new log build starts
/// without those who have not opened Radica since. What was published and is
/// missing now is kept unless [`withdrawn`].
///
/// Opt-out: a persona with `#noindex` in its bio is left out everywhere,
/// comments on others' feeds included; so is one whose feed was not read.
///
/// Posts read as their author last edited them (Radica keeps edits in a log
/// of their own).
///
/// A feed read is kept (`App::feed_cache`) until the node reports it changed
/// or [`FEED_REFRESH`] passes, so a sync reads the log and what changed.
/// Feeds are read one after another (the node client serializes requests),
/// so one the network cannot deliver holds up the rest until the node's
/// timeout: it is skipped for [`MISS_RETRY`] after that.
async fn radica_docs(
    app: &App,
    source: &str,
    state: &[u8],
    app_path: &str,
) -> Result<(Vec<Doc>, HashSet<String>)> {
    use clover_extract::radica;
    let mut queue: Vec<String> = radica::log_authors(state)?;
    let mut seen: HashSet<String> = queue.iter().cloned().collect();
    let accounts = app.db.accounts(source).await?;
    for author in accounts.iter().filter_map(|a| a.author.as_ref()) {
        if seen.insert(author.clone()) {
            queue.push(author.clone());
        }
    }
    // Unread edits: the posts as first published.
    let edits_id = radica::post_edits_id_in(app_path);
    let edits = match app
        .node
        .get(ContractInstanceId::from_str(&edits_id).map_err(|e| anyhow!("{edits_id}: {e}"))?)
        .await
    {
        Ok(Some(state)) => radica::post_edits(&state).unwrap_or_else(|e| {
            warn!("Radica post edits not read: {e:#}");
            Default::default()
        }),
        Ok(None) => Default::default(),
        Err(e) => {
            warn!("Radica post edits not read: {e:#}");
            Default::default()
        }
    };
    let mut docs = Vec::new();
    let mut unread = HashSet::new();
    let mut feeds: HashMap<String, FeedRead> = HashMap::new();
    // Authors whose own feed was read and who did not opt out.
    let mut shown: HashSet<String> = HashSet::new();
    let mut opted_out: HashSet<String> = HashSet::new();
    while let Some(author) = queue.pop() {
        let (Some(key), Some(current), Some(previous)) = (
            radica::item_key_feed_id_in(app_path, &author),
            radica::feed_id_in(app_path, &author),
            radica::previous_feed_id_in(app_path, &author),
        ) else {
            continue;
        };
        let mut read = None;
        for feed in [current, previous] {
            if let Some(s) = cached_feed(app, &feed).await {
                read = Some((feed, s));
                break;
            }
        }
        let Some((feed, state)) = read else {
            unread.insert(key);
            continue;
        };
        let feed_docs = match radica::extract_feed_edited_in(app_path, &feed, &state, &edits) {
            Ok(ex) => ex.docs,
            Err(e) => {
                warn!(feed, "Radica feed not read: {e:#}");
                unread.insert(key);
                continue;
            }
        };
        let Deletions { deleted } =
            serde_json::from_slice(&state).context("decoding Radica feed deletions")?;
        feeds.insert(
            key.clone(),
            FeedRead {
                owner: author.clone(),
                deleted: deleted.into_keys().collect(),
            },
        );
        for mut d in feed_docs {
            // The feed owner's own docs (its profile, its posts) carry its opt-out.
            let own = d.item_key == "profile" || d.item_key.starts_with("post/");
            if own && let Some(a) = &d.author {
                if d.noindex {
                    opted_out.insert(a.clone());
                } else {
                    shown.insert(a.clone());
                }
            }
            if let Some(a) = &d.author
                && seen.insert(a.clone())
            {
                queue.push(a.clone());
            }
            d.item_key = format!("{key}/{}", d.item_key);
            d.reply_to = d.reply_to.map(|k| format!("{key}/{k}"));
            docs.push(d);
        }
    }
    docs.retain(|d| {
        d.author
            .as_ref()
            .is_some_and(|a| shown.contains(a) && !opted_out.contains(a))
    });
    let held: HashSet<&str> = docs.iter().map(|d| d.item_key.as_str()).collect();
    for a in accounts.iter().filter(|a| !a.disabled) {
        let Some(author) = &a.author else { continue };
        let posts = app.db.live_posts(&a.config.name).await?;
        let boosts = app.db.boosts(&a.config.name).await?;
        unread.extend(
            posts
                .into_iter()
                .map(|p| p.post)
                .chain(boosts.into_iter().map(|b| b.0))
                .filter(|k| !held.contains(k.as_str()))
                .filter(|k| !withdrawn(k, author, &feeds, &opted_out)),
        );
    }
    Ok((docs, unread))
}

pub async fn sync(data: &Ctx, s: &db::Source) -> Result<()> {
    let name = &s.config.name;
    let Read { kind, docs, unread } = docs(data, s).await?;

    let profiles: HashMap<&str, &Doc> = docs
        .iter()
        .filter(|d| d.kind == DocKind::Profile)
        .filter_map(|d| Some((d.author.as_deref()?, d)))
        .collect();
    let posts: Vec<&Doc> = docs
        .iter()
        .filter(|d| d.kind != DocKind::Profile && !d.noindex)
        .collect();

    if !is_index(&kind) {
        // One account: a user's, on their subdomain.
        if s.persona.is_none() {
            bail!("{kind} has a single author: link it to an account on a user subdomain instead");
        }
        if !is_user_allowed(&kind) {
            bail!("{kind} contracts cannot be linked to an account");
        }
        let actor = DbActor::local(&data.domain, s);
        let posts = posts.into_iter().map(|d| (&actor, d)).collect();
        return post_all(
            data,
            &kind,
            posts,
            &[&actor],
            None,
            &unread,
            &HashMap::new(),
        )
        .await;
    }

    // Accounts by author (`None`: the group), made as authors show up.
    let mut accounts: BTreeMap<Option<String>, db::Source> = data
        .db
        .accounts(name)
        .await?
        .into_iter()
        .map(|a| (a.author.clone(), a))
        .collect();
    let mut taken: HashSet<String> = accounts
        .values()
        .map(|a| ap::account_host(&data.domain, &a.config.name).0)
        .collect();
    taken.insert(name.clone());
    let group_profile = (
        Some(
            s.config
                .display_name
                .clone()
                .unwrap_or_else(|| name.clone()),
        ),
        s.config.summary.clone(),
    );
    let before = accounts.len();
    ensure(data, s, &mut accounts, &mut taken, None, group_profile).await?;
    for author in posts.iter().filter_map(|d| d.author.as_deref()) {
        let profile = profiles.get(author);
        let display = profile.map_or_else(|| short(author), |p| p.title.clone());
        let summary = profile
            .filter(|p| !p.text.is_empty())
            .map(|p| render_text(&p.text));
        let avatar = profile.and_then(|p| p.attachments.first().cloned());
        ensure(
            data,
            s,
            &mut accounts,
            &mut taken,
            Some(author),
            (Some(display), summary),
        )
        .await?;
        if let Some(a) = accounts.get_mut(&Some(author.to_owned())) {
            set_avatar(data, a, avatar.as_deref()).await?;
        }
    }

    let actors: BTreeMap<Option<String>, DbActor> = accounts
        .iter()
        .map(|(author, a)| (author.clone(), DbActor::local(&data.domain, a)))
        .collect();
    // A disabled account (spam) posts nothing; what it posted is withdrawn below.
    let posts = posts
        .into_iter()
        .filter(|d| !accounts[&d.author].disabled)
        .map(|d| (&actors[&d.author], d))
        .collect();
    let all: Vec<&DbActor> = actors.values().collect();
    let made = actors.len() > before;
    // Mentions of an author name their account here (disabled ones aside).
    let names: HashMap<String, String> = accounts
        .iter()
        .filter(|(_, a)| !a.disabled)
        .filter_map(|(author, a)| Some((author.clone()?, a.config.name.clone())))
        .collect();
    let result = post_all(
        data,
        &kind,
        posts,
        &all,
        Some(&actors[&None]),
        &unread,
        &names,
    )
    .await;
    // New Radica personas' feeds are watched from now on.
    if made {
        data.sources_changed.notify_one();
    }
    result
}

/// Keep an unclaimed account's avatar current (`raw`: see `crate::media`).
async fn set_avatar(data: &Ctx, a: &mut db::Source, raw: Option<&str>) -> Result<()> {
    let r = raw.and_then(crate::media::ref_of);
    if a.persona.is_some() || a.avatar == r {
        return Ok(());
    }
    if let Some(raw) = raw {
        crate::media::add(&data.db, raw).await?;
    }
    data.db.set_avatar(&a.config.name, r.as_deref()).await?;
    a.avatar = r;
    Ok(())
}

/// Publishes `posts` (each with the account posting it), boosted by `group`
/// when there is one, and retracts what the `accounts` posted before that is
/// gone, unless `unread` names its key or a part that prefixes it. A reply answers the post
/// its `reply_to` names; mentions of the authors in `names` link their accounts.
/// A repost of a published post is a boost without words of its own, a quote
/// with them.
async fn post_all(
    data: &Ctx,
    kind: &str,
    mut posts: Vec<(&DbActor, &Doc)>,
    accounts: &[&DbActor],
    group: Option<&DbActor>,
    unread: &HashSet<String>,
    names: &HashMap<String, String>,
) -> Result<()> {
    let by_key: HashMap<&str, &DbActor> = posts
        .iter()
        .map(|(a, d)| (d.item_key.as_str(), *a))
        .collect();
    // Reposts last: what they share is published first.
    posts.sort_by_key(|(_, d)| d.repost_of.is_some());
    let now = Utc::now().timestamp();
    let mut problems = Vec::new();
    let mut wanted: HashSet<(String, String)> = HashSet::new();
    let mut boosts: HashSet<(String, String)> = HashSet::new();
    for (actor, d) in posts {
        // The live ActivityPub id of a post of this sync, by its key.
        let published = async |k: Option<&str>| -> Result<Option<String>> {
            let Some((k, a)) = k.and_then(|k| Some((k, by_key.get(k)?))) else {
                return Ok(None);
            };
            Ok(data
                .db
                .post(&a.key, k)
                .await?
                .filter(|p| !p.deleted)
                .map(|p| p.ap_id))
        };
        let quote = published(d.repost_of.as_deref()).await?;
        if d.repost_of.is_some() && d.text.trim().is_empty() && d.attachments.is_empty() {
            // ponytail: a repost of a post the bridge does not publish is left out.
            if let Some(object) = quote {
                boosts.insert((actor.key.clone(), d.item_key.clone()));
                let known = data
                    .db
                    .boosts(&actor.key)
                    .await?
                    .into_iter()
                    .find(|b| b.0 == d.item_key);
                // Without a time: when first seen (0: tracked before times were).
                let at = d.ts.map(|ms| (ms / 1000) as i64).unwrap_or_else(|| {
                    known
                        .as_ref()
                        .map(|b| b.2)
                        .filter(|t| *t != 0)
                        .unwrap_or(now)
                });
                match known {
                    Some((_, o, t)) if o == object => {
                        if t != at {
                            data.db
                                .add_boost(&actor.key, &d.item_key, &object, at)
                                .await?;
                        }
                    }
                    _ => match ap::send_boost(data, actor, &object, false).await {
                        Ok(()) => {
                            data.db
                                .add_boost(&actor.key, &d.item_key, &object, at)
                                .await?
                        }
                        Err(e) => problems.push(format!("boosting: {e:#}")),
                    },
                }
            }
            continue;
        }
        wanted.insert((actor.key.clone(), d.item_key.clone()));
        // The parent's id as published (posted again after a withdrawal: a new one).
        let in_reply_to = match published(d.reply_to.as_deref()).await? {
            Some(id) => Some(id),
            None => d
                .reply_to
                .as_deref()
                .and_then(|k| Some(ap::post_url(&data.domain, &by_key.get(k)?.key, k).to_string())),
        };
        let mut content = link_mentions(&render(d), &data.domain, names);
        // Shown by servers without quote posts; Mastodon hides it under the quote.
        if let Some(q) = &quote {
            // An id of ours: only these need escaping (ammonia's clean_text escapes `/` too).
            let q = q
                .replace('&', "&amp;")
                .replace('"', "&quot;")
                .replace('<', "&lt;");
            content.push_str(&format!(
                r#"<p class="quote-inline">RE: <a href="{q}">{q}</a></p>"#
            ));
        }
        let w = Wanted {
            post: d.item_key.clone(),
            content,
            url: link(kind, &d.link),
            in_reply_to,
            // Without a time: when first seen (later syncs keep it).
            published: d.ts.map_or(now, |ms| (ms / 1000) as i64),
            sensitive: d.nsfw,
            attachments: d.attachments.clone(),
            quote,
        };
        match publish(data, actor, w).await {
            Ok(Some(created)) => {
                if let Some(g) = group.filter(|_| !actor.group)
                    && let Err(e) = ap::send_boost(data, g, &created.ap_id, false).await
                {
                    problems.push(format!("boosting: {e:#}"));
                }
            }
            Ok(_) => {}
            Err(e) => problems.push(format!("publishing: {e:#}")),
        }
    }
    // Gone from the contract: retracted, boosts undone.
    for actor in accounts {
        let kept = |post: &str| {
            unread.contains(post)
                || post
                    .split_once('/')
                    .is_some_and(|(part, _)| unread.contains(part))
        };
        for p in data.db.live_posts(&actor.key).await? {
            // Replies its owner wrote (a claimed account): not the contract's.
            if p.post.starts_with(crate::sync::CLAIMED_POST_PREFIX) {
                continue;
            }
            if !kept(&p.post)
                && !wanted.contains(&(actor.key.clone(), p.post.clone()))
                && let Err(e) = retract(data, actor, &p.post).await
            {
                problems.push(format!("retracting: {e:#}"));
            }
        }
        for (post, object, _) in data.db.boosts(&actor.key).await? {
            if kept(&post) || boosts.contains(&(actor.key.clone(), post.clone())) {
                continue;
            }
            match ap::send_boost(data, actor, &object, true).await {
                Ok(()) => data.db.remove_boost(&actor.key, &post).await?,
                Err(e) => problems.push(format!("undoing a boost: {e:#}")),
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(problems.join("; ")))
    }
}

/// Classify by code hash and state; River rooms are recognised by the code
/// hash River's pointer names, read only when nothing else matched.
///
/// ponytail: Atlas and Delta pointers are not resolved, only their known code
/// hashes; the admin picks the kind for newer ones.
/// The kind of a contract an admin bridges on its own subdomain (`kind`:
/// as set, else detected), or why it cannot be: not on the network, or a
/// single author's (its owner links that in the portal).
pub async fn check_multi_user(
    data: &App,
    contract: &str,
    kind: Option<&str>,
) -> Result<std::result::Result<String, String>> {
    let Ok(id) = ContractInstanceId::from_str(contract) else {
        return Ok(Err(format!("{contract} is not a contract id")));
    };
    let Some((state, _, code_hash)) = data.node.get_contract(id).await? else {
        return Ok(Err(format!(
            "the contract {contract} is not on the network"
        )));
    };
    let kind = match kind {
        Some(k) => k.to_owned(),
        None => detect(data, contract, &code_hash, &state).await?,
    };
    Ok(if is_index(&kind) {
        Ok(kind)
    } else {
        Err(format!(
            "{kind} has a single author: its owner links it to an account in the portal"
        ))
    })
}

async fn detect(data: &App, id: &str, code_hash: &str, state: &[u8]) -> Result<String> {
    let kind = classify(id, code_hash, state, &Resolved::default(), || Ok(None))?;
    if kind != Kind::Unknown {
        return Ok(kind.name().into());
    }
    let pointer = ContractInstanceId::from_str(river::ROOM_POINTER_ID)
        .map_err(|e| anyhow!("River pointer id: {e}"))?;
    let resolved = Resolved {
        river_room: match data.node.get(pointer).await? {
            Some(p) => river::room_code_hash_from_pointer(&p).ok(),
            None => None,
        },
        ..Default::default()
    };
    Ok(classify(id, code_hash, state, &resolved, || Ok(None))?
        .name()
        .into())
}

/// Make the account of `author` (`None`: the group) if missing, and keep its
/// profile current.
async fn ensure(
    data: &Ctx,
    s: &db::Source,
    accounts: &mut BTreeMap<Option<String>, db::Source>,
    taken: &mut HashSet<String>,
    author: Option<&str>,
    (display_name, summary): (Option<String>, Option<String>),
) -> Result<()> {
    let key = author.map(str::to_owned);
    if let Some(a) = accounts.get_mut(&key) {
        // A claimed account's profile is its owner's.
        if a.persona.is_none()
            && (a.config.display_name != display_name || a.config.summary != summary)
        {
            data.db
                .set_profile(&a.config.name, display_name.as_deref(), summary.as_deref())
                .await?;
            a.config.display_name = display_name;
            a.config.summary = summary;
        }
        return Ok(());
    }
    let parent = &s.config.name;
    let user = match author {
        None => parent.clone(),
        Some(_) => unique(&slug(display_name.as_deref().unwrap_or_default()), taken),
    };
    taken.insert(user.clone());
    let name = format!("{user}.{parent}");
    // RSA key generation takes seconds: off the async threads.
    let keys = tokio::task::spawn_blocking(generate_actor_keypair).await??;
    data.db
        .create_account(&db::NewAccount {
            name: &name,
            parent,
            author,
            display_name: display_name.as_deref(),
            summary: summary.as_deref(),
            enabled: s.config.enabled,
            private_key: &keys.private_key,
            public_key: &keys.public_key,
        })
        .await?;
    info!(source = %parent, account = %ap::handle(&data.domain, &name), "account made");
    let made = data
        .db
        .source(&name)
        .await?
        .context("account just made is missing")?;
    accounts.insert(key, made);
    Ok(())
}

/// Radica mentions (`@` and a persona's 64 hex key) in post HTML: a mention
/// link (as Mastodon writes them, see `ap::mention_tags`) when the persona has
/// an account in `names`, else the key shortened.
fn link_mentions(html: &str, domain: &str, names: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find('@') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let key_len = after.bytes().take_while(u8::is_ascii_hexdigit).count();
        if key_len != 64 {
            out.push('@');
            rest = after;
            continue;
        }
        let key = after[..64].to_ascii_lowercase();
        match names.get(&key) {
            Some(name) => {
                let (user, host) = ap::account_host(domain, name);
                out.push_str(&format!(
                    r#"<span class="h-card"><a href="{}://{host}/@{user}" class="u-url mention">@<span>{user}</span></a></span>"#,
                    ap::scheme()
                ));
            }
            None => out.push_str(&format!("@{}…", &key[..8])),
        }
        rest = &after[64..];
    }
    out.push_str(rest);
    out
}

/// A doc as post HTML: Markdown rendered, the title of a page on top, sanitized.
fn render(d: &Doc) -> String {
    let mut html = String::new();
    if d.kind == DocKind::Page && !d.title.is_empty() {
        html.push_str(&format!(
            "<p><strong>{}</strong></p>",
            ammonia::clean_text(&d.title)
        ));
    }
    html.push_str(&render_text(&d.text));
    ammonia::clean(&html)
}

fn render_text(markdown: &str) -> String {
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, pulldown_cmark::Parser::new(markdown));
    ammonia::clean(&link_urls(&html))
}

/// Bare `http(s)://` URLs in HTML text as links: Mastodon shows remote posts'
/// HTML as it comes, without linking. Text inside a link is left alone.
fn link_urls(html: &str) -> String {
    let mut finder = linkify::LinkFinder::new();
    finder.kinds(&[linkify::LinkKind::Url]);
    let mut out = String::with_capacity(html.len());
    let mut in_link = 0usize;
    let mut rest = html;
    while !rest.is_empty() {
        if rest.starts_with('<') {
            let end = rest.find('>').map_or(rest.len(), |i| i + 1);
            let tag = &rest[..end];
            if tag.starts_with("<a ") || tag == "<a>" {
                in_link += 1;
            } else if tag.starts_with("</a") {
                in_link = in_link.saturating_sub(1);
            }
            out.push_str(tag);
            rest = &rest[end..];
            continue;
        }
        let end = rest.find('<').unwrap_or(rest.len());
        let text = &rest[..end];
        if in_link > 0 {
            out.push_str(text);
        } else {
            for span in finder.spans(text) {
                match span.kind() {
                    Some(_) => out.push_str(&format!(r#"<a href="{0}">{0}</a>"#, span.as_str())),
                    None => out.push_str(span.as_str()),
                }
            }
        }
        rest = &rest[end..];
    }
    out
}

/// A website page's link, opened through the public gateway (as feed posts are).
fn link(kind: &str, link: &str) -> Option<String> {
    let rest = link.strip_prefix("freenet:")?;
    (kind == kinds::WEBSITE).then(|| format!("{}/v1/contract/web/{rest}", crate::sync::GATEWAY))
}

/// An author without a profile: keys are shortened.
fn short(author: &str) -> String {
    if author.chars().count() > 24 {
        format!("{}…", author.chars().take(8).collect::<String>())
    } else {
        author.to_owned()
    }
}

/// An account name from a display name: `a-z 0-9 _`, room left for a suffix.
///
/// ponytail: letters outside ASCII are dropped, not transliterated.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    let out: String = out.chars().take(24).collect();
    match out.trim_end_matches('_') {
        "" => "anon".into(),
        s => s.into(),
    }
}

fn unique(base: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(base) {
        return base.into();
    }
    (2..)
        .map(|n| format!("{base}_{n}"))
        .find(|c| !taken.contains(c))
        .expect("some suffix is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("Ada Lovelace"), "ada_lovelace");
        assert_eq!(slug("  --Bob!! "), "bob");
        assert_eq!(slug("日本"), "anon");
        assert!(fedlink_core::valid_account(&slug(&"x".repeat(80))));
        let taken: HashSet<String> = ["bob".into(), "bob_2".into()].into();
        assert_eq!(unique("bob", &taken), "bob_3");
        assert_eq!(unique("ada", &taken), "ada");
        assert_eq!(
            short("8ZyomK9qgCFGavjjT45q9oCvb7NVstpQPdKWvFKvMvyv"),
            "8ZyomK9q…"
        );
    }

    #[test]
    fn only_deleted_radica_items_are_withdrawn() {
        let read: Deletions =
            serde_json::from_str(r#"{"owner":"ada","posts":{},"deleted":{"p2":{"sig":"x"}}}"#)
                .unwrap();
        let feeds: HashMap<String, FeedRead> = [(
            "F".to_owned(),
            FeedRead {
                owner: "ada".into(),
                deleted: read.deleted.into_keys().collect(),
            },
        )]
        .into();
        let out = |who: &[&str]| who.iter().map(|w| (*w).to_owned()).collect();
        let none: HashSet<String> = out(&[]);
        // Not carried over to the current build: kept.
        assert!(!withdrawn("F/post/p1", "ada", &feeds, &none));
        assert!(!withdrawn("F/comment/p1/bob:c1", "bob", &feeds, &none));
        // A deleted post goes with its comments.
        assert!(withdrawn("F/post/p2", "ada", &feeds, &none));
        assert!(withdrawn("F/comment/p2/bob:c1", "bob", &feeds, &none));
        // Opting out withdraws one's items and what is on one's feed.
        assert!(withdrawn(
            "F/comment/p1/bob:c1",
            "bob",
            &feeds,
            &out(&["bob"])
        ));
        assert!(withdrawn(
            "F/comment/p1/bob:c1",
            "bob",
            &feeds,
            &out(&["ada"])
        ));
        // A feed not read says nothing.
        assert!(!withdrawn("G/post/p2", "ada", &feeds, &none));
    }

    #[test]
    fn bare_urls_are_linked() {
        assert_eq!(
            render_text(
                "see https://a.example/x?b=1&c=2, or [here](https://b.example/) https://b.example/"
            ),
            "<p>see <a href=\"https://a.example/x?b=1&amp;c=2\" rel=\"noopener noreferrer\">https://a.example/x?b=1&amp;c=2</a>, or <a href=\"https://b.example/\" rel=\"noopener noreferrer\">here</a> <a href=\"https://b.example/\" rel=\"noopener noreferrer\">https://b.example/</a></p>\n"
        );
        assert_eq!(
            render_text("no scheme: a.example"),
            "<p>no scheme: a.example</p>\n"
        );
    }

    #[test]
    fn mentions() {
        let ada = "357f237a0f63178b32ae40e6ebfca3f45edfc5fdfd20dacab46ab83385a1ba54";
        let names: HashMap<String, String> = [(ada.to_owned(), "ada.radica".to_owned())].into();
        let other = "1".repeat(64);
        assert_eq!(
            link_mentions(
                &format!("<p>@{ada} hi @{other}, me@x</p>"),
                "b.example",
                &names
            ),
            r#"<p><span class="h-card"><a href="https://radica.b.example/@ada" class="u-url mention">@<span>ada</span></a></span> hi @11111111…, me@x</p>"#
        );
        // Longer than a key: left alone.
        let long = format!("@{}", "a".repeat(70));
        assert_eq!(link_mentions(&long, "b.example", &names), long);
    }

    #[test]
    fn rendering() {
        let doc = |kind, title: &str, text: &str| Doc {
            item_key: "k".into(),
            kind,
            title: title.into(),
            text: text.into(),
            link: "freenet:ID/a.html".into(),
            author: None,
            ts: None,
            noindex: false,
            nsfw: false,
            preview: None,
            media: None,
            reply_to: None,
            repost_of: None,
            attachments: Vec::new(),
        };
        assert_eq!(
            render(&doc(DocKind::Peep, "Ada", "hi **there**<script>x</script>")),
            "<p>hi <strong>there</strong></p>\n"
        );
        assert!(
            render(&doc(DocKind::Page, "A <b>page</b>", "text"))
                .starts_with("<p><strong>A &lt;b&gt;page&lt;/b&gt;</strong></p>")
        );
        assert_eq!(
            link(kinds::WEBSITE, "freenet:ID/a.html").as_deref(),
            Some("https://try.freenet.org/v1/contract/web/ID/a.html")
        );
        assert_eq!(link(kinds::RIVER_ROOM, "freenet:ID/x"), None);
    }
}
