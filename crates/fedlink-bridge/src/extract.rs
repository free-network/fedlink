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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;

use activitypub_federation::http_signatures::generate_actor_keypair;
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use clover_extract::classify::{Kind, Resolved, classify};
use clover_extract::{Doc, DocKind, kinds, river};
use freenet_stdlib::prelude::ContractInstanceId;
use tracing::info;

use crate::ap::{self, DbActor};
use crate::sync::{Wanted, publish, retract};
use crate::{App, Ctx, db};

/// Kinds with many users, bridged on a subdomain with an account per author.
pub fn is_index(kind: &str) -> bool {
    matches!(
        kind,
        kinds::RIVER_ROOM
            | kinds::CALLIOPE_BOARD
            | kinds::CALLIOPE_THREAD
            | kinds::FREEBIRD_DIRECTORY
            | kinds::ATLAS_INDEX
            | kinds::ASOCIAL_STORE
    )
}

/// Single-author kinds a portal user may link to an account. An allowlist,
/// so a kind clover-extract adds later stays off until it is listed here.
pub fn is_user_allowed(kind: &str) -> bool {
    matches!(
        kind,
        kinds::WEBSITE
            | kinds::DELTA_SITE
            | kinds::FREEBIRD_FEED
            | kinds::RADICA_FEED
            | kinds::PIXIE_ALBUM
            | kinds::PIXIE_IMAGE
    )
}

/// Every kind an extracted contract can be read as, for the admin UI.
pub fn kinds() -> Vec<String> {
    clover_extract::classify::KIND_NAMES
        .iter()
        .filter(|k| !matches!(**k, kinds::UNKNOWN | kinds::APP_OWNED))
        .map(|k| k.to_string())
        .collect()
}

/// The docs of an extracted source's contract, and the kind read.
pub async fn docs(app: &App, s: &db::Source) -> Result<(String, Vec<Doc>)> {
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
    let docs = clover_extract::read::read(&kind, contract, &code_hash, &state, &params)?;
    Ok((kind, docs))
}

pub async fn sync(data: &Ctx, s: &db::Source) -> Result<()> {
    let name = &s.config.name;
    let (kind, docs) = docs(data, s).await?;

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
        return post_all(data, &kind, posts, &[&actor], None).await;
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
    ensure(data, s, &mut accounts, &mut taken, None, group_profile).await?;
    for author in posts.iter().filter_map(|d| d.author.as_deref()) {
        let profile = profiles.get(author);
        let display = profile.map_or_else(|| short(author), |p| p.title.clone());
        let summary = profile
            .filter(|p| !p.text.is_empty())
            .map(|p| render_text(&p.text));
        ensure(
            data,
            s,
            &mut accounts,
            &mut taken,
            Some(author),
            (Some(display), summary),
        )
        .await?;
    }

    let actors: BTreeMap<Option<String>, DbActor> = accounts
        .iter()
        .map(|(author, a)| (author.clone(), DbActor::local(&data.domain, a)))
        .collect();
    let posts = posts.into_iter().map(|d| (&actors[&d.author], d)).collect();
    let all: Vec<&DbActor> = actors.values().collect();
    post_all(data, &kind, posts, &all, Some(&actors[&None])).await
}

/// Publishes `posts` (each with the account posting it), boosted by `group`
/// when there is one, and retracts what the `accounts` posted before that is gone.
async fn post_all(
    data: &Ctx,
    kind: &str,
    posts: Vec<(&DbActor, &Doc)>,
    accounts: &[&DbActor],
    group: Option<&DbActor>,
) -> Result<()> {
    let now = Utc::now().timestamp();
    let mut problems = Vec::new();
    let mut wanted: HashSet<(String, String)> = HashSet::new();
    for (actor, d) in posts {
        wanted.insert((actor.key.clone(), d.item_key.clone()));
        let w = Wanted {
            post: d.item_key.clone(),
            content: render(d),
            url: link(kind, &d.link),
            in_reply_to: None,
            // Without a time: when first seen (later syncs keep it).
            published: d.ts.map_or(now, |ms| (ms / 1000) as i64),
            sensitive: d.nsfw,
        };
        match publish(data, actor, w).await {
            Ok(Some(created)) => {
                if let Some(g) = group.filter(|_| !actor.group)
                    && let Err(e) = ap::send_boost(data, g, &created).await
                {
                    problems.push(format!("boosting: {e:#}"));
                }
            }
            Ok(_) => {}
            Err(e) => problems.push(format!("publishing: {e:#}")),
        }
    }
    // Gone from the contract: retracted.
    for actor in accounts {
        for p in data.db.live_posts(&actor.key).await? {
            if !wanted.contains(&(actor.key.clone(), p.post.clone()))
                && let Err(e) = retract(data, actor, &p.post).await
            {
                problems.push(format!("retracting: {e:#}"));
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
/// The kind of contract `id` (base58), as [`sync`] will read it.
pub async fn kind_of(app: &App, id: &str) -> Result<String> {
    let instance =
        ContractInstanceId::from_str(id).map_err(|e| anyhow!("contract id {id}: {e}"))?;
    let (state, _, code_hash) = app
        .node
        .get_contract(instance)
        .await?
        .with_context(|| format!("contract {id} is not on the network"))?;
    detect(app, id, &code_hash, &state).await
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
    ammonia::clean(&html)
}

/// A website page's link, opened through the reader's own node (as feed posts are).
fn link(kind: &str, link: &str) -> Option<String> {
    let rest = link.strip_prefix("freenet:")?;
    (kind == kinds::WEBSITE).then(|| format!("http://127.0.0.1:7509/v1/contract/web/{rest}"))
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
            Some("http://127.0.0.1:7509/v1/contract/web/ID/a.html")
        );
        assert_eq!(link(kinds::RIVER_ROOM, "freenet:ID/x"), None);
    }

    #[test]
    fn user_kinds_are_single_author() {
        for k in clover_extract::classify::KIND_NAMES {
            assert!(!(is_user_allowed(k) && is_index(k)), "{k}");
        }
        assert!(is_user_allowed(kinds::FREEBIRD_FEED));
        assert!(!is_user_allowed(kinds::UNKNOWN) && !is_user_allowed(kinds::FREEBIRD_INBOX));
    }
}
