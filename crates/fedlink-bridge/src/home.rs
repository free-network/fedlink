//! The bridge's public homepage: on the main domain its accounts and its
//! subdomains, on a subdomain that subdomain's accounts.

use axum::Json;
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::ap::{self, Error};
use crate::{Ctx, db};

/// One account on the page.
#[derive(Clone)]
struct Entry {
    /// The account's name on this host: its profile is `/@{user}`.
    user: String,
    handle: String,
    name: Option<String>,
    summary: Option<String>,
    posts: i64,
    followers: i64,
    /// Accounts it follows.
    following: i64,
    /// Whether it liked any post (a tab then lists them).
    likes: bool,
    /// A media ref (`/media/<ref>`).
    avatar: Option<String>,
    /// Accounts it also is: actor id, and handle when the bridge knows it.
    also_known_as: Vec<(String, Option<String>)>,
}

pub async fn page(headers: HeaderMap, data: Ctx) -> Result<Response, Error> {
    let host = ap::request_host(&headers, &data.domain);
    let domain = &data.domain;
    let mut accounts = Vec::new();
    let mut subdomains = Vec::new();
    let sources = data.db.sources().await?;
    if host == domain {
        for s in &sources {
            // Accounts on subdomains are named `user.sub`.
            if !s.config.enabled || s.parent.is_some() || s.config.name.contains('.') {
                continue;
            }
            if s.is_index() {
                subdomains.push((
                    format!("{}.{domain}", s.config.name),
                    s.config.display_name.clone(),
                ));
            } else if s.is_account() {
                accounts.push(entry(&data, s).await?);
            }
        }
        for p in data.db.personas().await? {
            if let Some(sub) = p.subdomain {
                subdomains.push((format!("{sub}.{domain}"), None));
            }
        }
        subdomains.sort();
    } else if let Some(sub) = subdomain(domain, host) {
        for s in &sources {
            if on_subdomain(s, sub) {
                accounts.push(entry(&data, s).await?);
            }
        }
        // The group account first.
        accounts.sort_by_key(|e| !e.handle.starts_with(&format!("@{sub}@")));
    }
    let look = look(&data, host).await?;
    if accounts.is_empty() && subdomains.is_empty() && host != domain {
        return Ok((
            StatusCode::NOT_FOUND,
            Html(render(host, domain, &look, &[], &[], false)),
        )
            .into_response());
    }
    let feed = !feed_accounts(&data, host).await?.is_empty();
    Ok(Html(render(host, domain, &look, &accounts, &subdomains, feed)).into_response())
}

/// The subdomain `host` is on.
fn subdomain<'a>(domain: &str, host: &'a str) -> Option<&'a str> {
    host.strip_suffix(domain)
        .and_then(|h| h.strip_suffix('.'))
        .filter(|s| fedlink_core::valid_account(s))
}

/// Whether `s` is listed on subdomain `sub`: an extracted contract's
/// accounts, or a portal persona's.
fn on_subdomain(s: &db::Source, sub: &str) -> bool {
    s.config.enabled
        && !s.disabled
        && (s.parent.as_deref() == Some(sub)
            || s.config.name.ends_with(&format!(".{sub}")) && s.parent.is_none())
}

/// The accounts whose posts `host`'s start page shows: on the main domain
/// all, on a subdomain its own.
async fn feed_accounts(data: &Ctx, host: &str) -> Result<Vec<String>, Error> {
    let sub = subdomain(&data.domain, host);
    if sub.is_none() && host != data.domain {
        return Ok(Vec::new());
    }
    Ok(data
        .db
        .sources()
        .await?
        .into_iter()
        .filter(|s| match sub {
            Some(sub) => on_subdomain(s, sub),
            None => s.config.enabled && !s.disabled && s.is_account(),
        })
        .map(|s| s.config.name)
        .collect())
}

async fn entry(data: &Ctx, s: &db::Source) -> Result<Entry, Error> {
    let (followers, following, posts, _) = data.db.counts(&s.config.name).await?;
    let likes = !data
        .db
        .likes_page(&s.config.name, None, 1)
        .await?
        .is_empty();
    Ok(Entry {
        following,
        likes,
        user: ap::account_host(&data.domain, &s.config.name).0,
        handle: ap::handle(&data.domain, &s.config.name),
        name: s.config.display_name.clone(),
        summary: s.config.summary.clone(),
        posts,
        followers,
        avatar: s.avatar.clone(),
        also_known_as: {
            let mut out = Vec::new();
            for id in &s.also_known_as {
                let handle = data.db.actor(id).await?.map(|a| a.handle);
                out.push((id.clone(), handle));
            }
            out
        },
    })
}

// Profile previews: a page per account (`/@user`) and its followers
// (`/@user/followers`), filled page by page from the preview API as the
// visitor scrolls.

/// Items per API page.
const PAGE: i64 = 20;

#[derive(Deserialize)]
pub struct Cursor {
    cursor: Option<String>,
}

/// One page of the preview API; `next` is the cursor for the page after it.
#[derive(Serialize)]
pub struct Page<T> {
    items: Vec<T>,
    next: Option<String>,
}

#[derive(Serialize)]
pub struct PostPreview {
    /// Sanitized HTML.
    content: String,
    url: Option<String>,
    id: String,
    /// Unix seconds.
    published: i64,
    sensitive: bool,
    /// Image URLs on this host (`/media/<ref>`).
    images: Vec<String>,
    /// What it answers, if it is a reply.
    reply: Option<ReplyPreview>,
    /// The post it quotes.
    quote: Option<ReplyPreview>,
    /// Who reposted it (its author is `by`).
    reposted_by: Option<Author>,
    /// Its own page (`/@user/posts/<id>`).
    link: String,
    /// Who wrote it.
    by: Author,
}

#[derive(Serialize)]
pub struct Author {
    name: String,
    handle: String,
    profile: String,
    /// Its avatar's URL on this host.
    avatar: Option<String>,
}

/// A post another one answers or quotes.
#[derive(Serialize)]
pub struct ReplyPreview {
    /// The post answered or quoted (its ActivityPub id).
    id: String,
    /// When it is one of ours: its author and the start of its text.
    handle: Option<String>,
    name: Option<String>,
    /// The author's profile.
    profile: Option<String>,
    /// The post's own page.
    link: Option<String>,
    excerpt: Option<String>,
}

/// Where `path` on `account_host` is linked from a page on `host`.
fn href(host: &str, account_host: &str, path: &str) -> String {
    if host == account_host {
        path.to_owned()
    } else {
        format!("{}://{account_host}{path}", ap::scheme())
    }
}

/// The page of post `ap_id` of account `name`, linked from `host`.
fn post_link(data: &Ctx, host: &str, name: &str, ap_id: &str) -> String {
    let (user, account_host) = ap::account_host(&data.domain, name);
    let id = ap_id.rsplit('/').next().unwrap_or_default();
    href(host, &account_host, &format!("/@{user}/posts/{id}"))
}

/// Account `name`, linked from `host`.
async fn author(data: &Ctx, host: &str, name: &str) -> Result<Author, Error> {
    let (user, account_host) = ap::account_host(&data.domain, name);
    let handle = ap::handle(&data.domain, name);
    let (display, avatar) = match data.db.source(name).await? {
        Some(s) => (s.config.display_name, s.avatar),
        None => (None, None),
    };
    Ok(Author {
        name: display.unwrap_or_else(|| handle.clone()),
        profile: href(host, &account_host, &format!("/@{user}")),
        avatar: avatar.as_deref().map(crate::media::path),
        handle,
    })
}

/// A post as the preview pages show it, seen from `host`.
async fn preview(data: &Ctx, host: &str, name: &str, p: db::Post) -> Result<PostPreview, Error> {
    let reply = match &p.in_reply_to {
        Some(r) => Some(reply_preview(data, host, r).await?),
        None => None,
    };
    let quote = match &p.quote {
        Some(q) => Some(reply_preview(data, host, q).await?),
        None => None,
    };
    Ok(PostPreview {
        content: ammonia::clean(&p.content),
        link: post_link(data, host, name, &p.ap_id),
        url: p.url,
        id: p.ap_id,
        published: p.published,
        sensitive: p.sensitive,
        images: p
            .attachments
            .iter()
            .map(|r| crate::media::path(r))
            .collect(),
        reply,
        quote,
        reposted_by: None,
        by: author(data, host, name).await?,
    })
}

/// Plain text of post HTML, cut to `max` characters.
fn excerpt(html: &str, max: usize) -> String {
    let mut text = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                text.push(' ');
            }
            c if !in_tag => text.push(c),
            _ => {}
        }
    }
    let text = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > max {
        format!("{}…", text.chars().take(max).collect::<String>())
    } else {
        text
    }
}

/// The preview of what `in_reply_to` names, seen from `host`.
async fn reply_preview(data: &Ctx, host: &str, in_reply_to: &str) -> Result<ReplyPreview, Error> {
    let mut r = ReplyPreview {
        id: in_reply_to.to_owned(),
        handle: None,
        name: None,
        profile: None,
        link: None,
        excerpt: None,
    };
    if let Some((name, post)) = data.db.post_by_ap_id(in_reply_to).await?
        && !post.deleted
        && let Some(s) = data.db.source(&name).await?
    {
        let (user, account_host) = ap::account_host(&data.domain, &name);
        r.handle = Some(ap::handle(&data.domain, &name));
        r.name = s.config.display_name;
        r.profile = Some(href(host, &account_host, &format!("/@{user}")));
        r.link = Some(post_link(data, host, &name, &post.ap_id));
        r.excerpt = Some(excerpt(&post.content, 140));
    }
    Ok(r)
}

#[derive(Serialize)]
pub struct FollowerPreview {
    actor: String,
    handle: Option<String>,
    name: Option<String>,
}

#[derive(Serialize)]
pub struct LikePreview {
    /// The post liked (its ActivityPub id).
    object: String,
    /// Unix seconds.
    at: i64,
}

/// `GET /api/preview/:user/following`: by actor id.
pub async fn following_api(
    Path(user): Path<String>,
    Query(q): Query<Cursor>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Json<Page<FollowerPreview>>, Error> {
    let source = ap::requested(&data, &headers, &user).await?;
    let rows = data
        .db
        .following_page(&source.config.name, q.cursor.as_deref(), PAGE)
        .await?;
    let next = (rows.len() as i64 == PAGE)
        .then(|| rows.last().map(|r| r.0.clone()))
        .flatten();
    Ok(Json(Page {
        items: rows
            .into_iter()
            .map(|(actor, handle, _)| FollowerPreview {
                actor,
                handle,
                name: None,
            })
            .collect(),
        next,
    }))
}

/// `GET /api/preview/:user/likes`: the posts it liked, newest first.
pub async fn likes_api(
    Path(user): Path<String>,
    Query(q): Query<Cursor>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Json<Page<LikePreview>>, Error> {
    let source = ap::requested(&data, &headers, &user).await?;
    // Cursor: "at:object" of the last one shown.
    let before = q
        .cursor
        .as_deref()
        .and_then(|c| c.split_once(':'))
        .and_then(|(at, o)| Some((at.parse().ok()?, o)));
    let rows = data
        .db
        .likes_page(&source.config.name, before, PAGE)
        .await?;
    let next = (rows.len() as i64 == PAGE)
        .then(|| rows.last().map(|(o, at)| format!("{at}:{o}")))
        .flatten();
    Ok(Json(Page {
        items: rows
            .into_iter()
            .map(|(object, at)| LikePreview { object, at })
            .collect(),
        next,
    }))
}

/// `GET /api/preview/:user/posts`: newest first.
pub async fn posts_api(
    Path(user): Path<String>,
    Query(q): Query<Cursor>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Json<Page<PostPreview>>, Error> {
    let source = ap::requested(&data, &headers, &user).await?;
    let host = ap::request_host(&headers, &data.domain);
    Ok(Json(feed(&data, host, &[source.config.name], q).await?))
}

/// `GET /api/preview/feed`: the posts of every account `host`'s start page
/// covers, newest first.
pub async fn feed_api(
    Query(q): Query<Cursor>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Json<Page<PostPreview>>, Error> {
    let host = ap::request_host(&headers, &data.domain);
    let names = feed_accounts(&data, host).await?;
    Ok(Json(feed(&data, host, &names, q).await?))
}

/// A page of the posts and boosts of the accounts `names`, newest first.
async fn feed(
    data: &Ctx,
    host: &str,
    names: &[String],
    q: Cursor,
) -> Result<Page<PostPreview>, Error> {
    // Cursor: "published:key" of the last item shown: a post's id, or a
    // boost's `boost:<account>/<post>`.
    let before = q
        .cursor
        .as_deref()
        .and_then(|c| c.split_once(':'))
        .and_then(|(at, id)| Some((at.parse().ok()?, id)));
    enum Item {
        /// Its account and it.
        Post(String, db::Post),
        /// What it shares.
        Boost(String),
    }
    let mut shown: Vec<(i64, String, Item)> = data
        .db
        .posts_page(names, before, PAGE)
        .await?
        .into_iter()
        .map(|(n, p)| (p.published, p.ap_id.clone(), Item::Post(n, p)))
        .chain(
            data.db
                .boosts_page(names, before, PAGE)
                .await?
                .into_iter()
                .map(|(key, object, at)| (at, key, Item::Boost(object))),
        )
        .collect();
    shown.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
    shown.truncate(PAGE as usize);
    let next = (shown.len() as i64 == PAGE)
        .then(|| shown.last().map(|(at, key, _)| format!("{at}:{key}")))
        .flatten();
    let mut items = Vec::with_capacity(shown.len());
    for (_, key, item) in shown {
        match item {
            Item::Post(n, p) => items.push(preview(data, host, &n, p).await?),
            // The post shared, while it is up.
            Item::Boost(object) => {
                let by = key
                    .strip_prefix("boost:")
                    .and_then(|k| k.split_once('/'))
                    .map(|(n, _)| n.to_owned())
                    .unwrap_or_default();
                if let Some((owner, p)) = data.db.post_by_ap_id(&object).await?
                    && !p.deleted
                {
                    let mut b = preview(data, host, &owner, p).await?;
                    b.reposted_by = Some(author(data, host, &by).await?);
                    items.push(b);
                }
            }
        }
    }
    Ok(Page { items, next })
}

/// `GET /api/preview/:user/followers`: by actor id.
pub async fn followers_api(
    Path(user): Path<String>,
    Query(q): Query<Cursor>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Json<Page<FollowerPreview>>, Error> {
    let source = ap::requested(&data, &headers, &user).await?;
    let rows = data
        .db
        .followers_page(&source.config.name, q.cursor.as_deref(), PAGE)
        .await?;
    let next = (rows.len() as i64 == PAGE)
        .then(|| rows.last().map(|r| r.0.clone()))
        .flatten();
    Ok(Json(Page {
        items: rows
            .into_iter()
            .map(|(actor, handle, name)| FollowerPreview {
                actor,
                handle,
                name,
            })
            .collect(),
        next,
    }))
}

/// `GET /@:user`: the account and its posts.
pub async fn profile(
    Path(user): Path<String>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Response, Error> {
    profile_page(user, headers, data, Tab::Posts).await
}

/// `GET /@:user/followers`.
pub async fn followers(
    Path(user): Path<String>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Response, Error> {
    profile_page(user, headers, data, Tab::Followers).await
}

/// `GET /@:user/following`.
pub async fn following(
    Path(user): Path<String>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Response, Error> {
    profile_page(user, headers, data, Tab::Following).await
}

/// `GET /@:user/likes`.
pub async fn likes(
    Path(user): Path<String>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Response, Error> {
    profile_page(user, headers, data, Tab::Likes).await
}

/// What a profile page lists.
#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Posts,
    Followers,
    Following,
    Likes,
}

impl Tab {
    /// Its path below `/@user` and its preview API, and its title.
    fn slug(self) -> &'static str {
        match self {
            Tab::Posts => "posts",
            Tab::Followers => "followers",
            Tab::Following => "following",
            Tab::Likes => "likes",
        }
    }
}

async fn profile_page(
    user: String,
    headers: HeaderMap,
    data: Ctx,
    tab: Tab,
) -> Result<Response, Error> {
    // The route is `/:user`: profiles are only the "@user" paths.
    let host = ap::request_host(&headers, &data.domain).to_owned();
    let found = match user.strip_prefix('@') {
        Some(u) => ap::requested(&data, &headers, u).await.ok(),
        None => None,
    };
    let Some(source) = found else {
        let body = "<section class=\"card\"><p class=\"muted\" style=\"margin:0\">No such account here.</p></section>";
        return Ok((
            StatusCode::NOT_FOUND,
            Html(shell(&host, &data.domain, &look(&data, &host).await?, body)),
        )
            .into_response());
    };
    let e = entry(&data, &source).await?;
    let mut look = look(&data, &host).await?;
    look.title = Some(match &e.name {
        Some(name) => format!("{name} ({})", e.handle),
        None => e.handle.clone(),
    });
    Ok(Html(shell(&host, &data.domain, &look, &profile_body(&e, tab))).into_response())
}

/// `GET /@:user/posts/:id`: one post, what it answers (linked) and the
/// replies to it, so a thread can be walked both ways.
pub async fn post_page(
    Path((user, id)): Path<(String, String)>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Response, Error> {
    let host = ap::request_host(&headers, &data.domain).to_owned();
    let source = match user.strip_prefix('@') {
        Some(u) => ap::requested(&data, &headers, u).await.ok(),
        None => None,
    };
    let found = match &source {
        Some(s) => {
            let ap_id = format!("{}/posts/{id}", ap::actor_url(&data.domain, &s.config.name));
            data.db
                .post_by_ap_id(&ap_id)
                .await?
                .filter(|(owner, p)| *owner == s.config.name && !p.deleted)
        }
        None => None,
    };
    let Some((name, p)) = found else {
        let body = "<section class=\"card\"><p class=\"muted\" style=\"margin:0\">No such post here.</p></section>";
        return Ok((
            StatusCode::NOT_FOUND,
            Html(shell(&host, &data.domain, &look(&data, &host).await?, body)),
        )
            .into_response());
    };
    let replies = data.db.replies(&p.ap_id).await?;
    let main = preview(&data, &host, &name, p).await?;
    let mut shown = Vec::with_capacity(replies.len());
    for (n, r) in replies {
        shown.push(preview(&data, &host, &n, r).await?);
    }
    // Inside <script>: no "</" may end it early.
    let json = serde_json::to_string(&serde_json::json!({ "post": main, "replies": shown }))?
        .replace("</", "<\\/");
    let body = format!(
        r#"<section class="card"><ul class="list feed" id="post"></ul></section>
<section class="card"><div class="card-header"><h2>Replies</h2><span class="muted">{n}</span></div><ul class="list feed" id="replies"></ul>{empty}</section>
<script>{RENDER_JS}
const DATA = {json};
document.getElementById('post').append(post(DATA.post));
// They all answer the post above: no need to say so.
for (const r of DATA.replies) {{ r.reply = null; document.getElementById('replies').append(post(r)); }}
</script>"#,
        n = shown.len(),
        empty = if shown.is_empty() {
            "<p class=\"muted\" style=\"margin:0\">No replies yet.</p>"
        } else {
            ""
        },
    );
    let look = look(&data, &host).await?;
    Ok(Html(shell(&host, &data.domain, &look, &body)).into_response())
}

fn profile_body(e: &Entry, tab: Tab) -> String {
    let user = esc(&e.user);
    let api = format!("/api/preview/{user}/{}", tab.slug());
    let count = |n: i64, what: &str| format!("<strong>{n}</strong> {what}");
    let mut parts = vec![
        (Tab::Posts, count(e.posts, "posts")),
        (Tab::Following, count(e.following, "following")),
        (Tab::Followers, count(e.followers, "followers")),
    ];
    if e.likes || tab == Tab::Likes {
        parts.push((Tab::Likes, "likes".into()));
    }
    let tabs = parts
        .into_iter()
        .map(|(t, label)| {
            let current = if t == tab {
                " aria-current=\"page\""
            } else {
                ""
            };
            let below = if t == Tab::Posts {
                String::new()
            } else {
                format!("/{}", t.slug())
            };
            format!("<a href=\"/@{user}{below}\"{current}>{label}</a>")
        })
        .collect::<String>();
    format!(
        r#"<section class="card profile"><div class="banner"></div>{avatar}<h1>{name}</h1><span class="muted">{handle}</span>{summary}{aliases}<p class="muted">Search <strong>{handle}</strong> in Mastodon or any fediverse app to follow it. <a href="/">All accounts</a></p><nav class="counts">{tabs}</nav></section>
<section class="card"><ul class="list feed" id="items" data-api="{api}" data-kind="{kind}"></ul><div id="end" class="loading"><span class="spinner"></span>Loading…</div></section>
<script>{RENDER_JS}{SCROLL_JS}</script>"#,
        name = e.name.as_deref().map(esc).unwrap_or_else(|| user.clone()),
        handle = esc(&e.handle),
        summary = e
            .summary
            .as_deref()
            .map(|s| format!("<div class=\"bio\">{}</div>", ammonia::clean(s)))
            .unwrap_or_default(),
        kind = tab.slug(),
        aliases = if e.also_known_as.is_empty() {
            String::new()
        } else {
            let links: Vec<String> = e
                .also_known_as
                .iter()
                .map(|(id, handle)| {
                    format!(
                        r#"<a href="{}" rel="me nofollow">{}</a>"#,
                        esc(id),
                        esc(handle.as_deref().unwrap_or(id))
                    )
                })
                .collect();
            format!(r#"<p class="muted">Also known as {}</p>"#, links.join(", "))
        },
        avatar = e
            .avatar
            .as_deref()
            .map(|r| {
                let src = esc(&crate::media::path(r));
                format!(r#"<img class="avatar" src="{src}" alt="">"#)
            })
            .unwrap_or_else(|| {
                let initial = e.name.as_deref().unwrap_or(&e.user).chars().next();
                format!(
                    r#"<span class="avatar" aria-hidden="true">{}</span>"#,
                    esc(&initial.map(String::from).unwrap_or_default())
                )
            }),
    )
}

/// Renders posts and followers. Post content is sanitized by the bridge;
/// everything else goes in as text.
const RENDER_JS: &str = r#"
function el(tag, cls, text) { const e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; }
function reply(r) {
  const box = el('div', 'reply-to muted');
  box.append('↪ Replying to ');
  if (r.handle) {
    // The post answered: its page; its author on hover.
    const who = el('a', null, (r.name || r.handle) + '\u2019s post');
    who.href = r.link || r.profile;
    who.title = r.handle;
    box.append(who);
    if (r.excerpt) box.append(el('q', null, r.excerpt));
  } else {
    const a = el('a', null, 'a post elsewhere');
    a.href = r.id; a.rel = 'nofollow noopener';
    box.append(a);
  }
  return box;
}
function quote(q) {
  const box = el('div', 'quote');
  if (q.handle) {
    const who = el('div', 'by'), a = el('a', null, q.name || q.handle);
    a.href = q.profile;
    who.append(a, ' ', el('span', 'muted', q.handle));
    const text = el('a', 'excerpt', q.excerpt || 'View post');
    text.href = q.link;
    box.append(who, text);
  } else {
    const a = el('a', null, 'A post elsewhere');
    a.href = q.id; a.rel = 'nofollow noopener';
    box.append(a);
  }
  return box;
}
function avatar(by) {
  if (!by.avatar) { const s = el('span', 'avatar', [...by.name.replace(/^@/, '')][0]); s.ariaHidden = 'true'; return s; }
  const img = el('img', 'avatar');
  img.src = by.avatar; img.alt = ''; img.loading = 'lazy';
  return img;
}
function post(p) {
  const li = el('li'), body = el('div', 'post');
  if (p.reposted_by) {
    const r = el('div', 'reply-to muted'), a = el('a', null, p.reposted_by.name);
    a.href = p.reposted_by.profile; a.title = p.reposted_by.handle;
    r.append('\u{1F501} ', a, ' reposted');
    li.append(r);
  }
  const head = el('div', 'post-head'), who = el('div', 'by'), author = el('a', null, p.by.name);
  author.href = p.by.profile;
  who.append(author, el('span', 'muted', p.by.handle));
  const when = el('a', 'muted', new Date(p.published * 1000).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' }));
  when.href = p.link;
  head.append(avatar(p.by), who, when);
  li.append(head);
  if (p.reply) li.append(reply(p.reply));
  body.innerHTML = p.content;
  if (p.images.length) {
    const g = el('div', 'images');
    for (const src of p.images) {
      const a = el('a'), img = el('img');
      img.src = src; img.alt = ''; img.loading = 'lazy';
      a.href = src; a.target = '_blank'; a.append(img); g.append(a);
    }
    body.append(g);
  }
  if (p.quote) {
    // The "RE: <link>" line is for servers without quote posts.
    for (const q of body.querySelectorAll('.quote-inline')) q.remove();
    body.append(quote(p.quote));
  }
  if (p.sensitive) { const d = el('details'); d.append(el('summary', null, 'Sensitive content'), body); li.append(d); } else li.append(body);
  if (p.url) { const o = el('a', 'muted', 'original'); o.href = p.url; o.rel = 'nofollow noopener'; li.append(o); }
  return li;
}
function liked(l) {
  const li = el('li'), a = el('a', null, l.object);
  a.href = l.object; a.rel = 'nofollow noopener';
  li.append(a, el('span', 'muted', new Date(l.at * 1000).toLocaleString()));
  return li;
}
function follower(f) {
  const li = el('li'), a = el('a', null, f.handle || f.actor);
  a.href = f.actor; a.rel = 'nofollow noopener';
  li.append(a);
  if (f.name) li.append(el('span', 'muted', f.name));
  return li;
}
"#;

/// Fetches the next page when the end of the list comes into view.
const SCROLL_JS: &str = r#"
const list = document.getElementById('items'), end = document.getElementById('end');
let next = null, done = false, busy = false;
async function more() {
  if (done || busy) return;
  busy = true;
  try {
    const r = await fetch(list.dataset.api + (next ? '?cursor=' + encodeURIComponent(next) : ''));
    if (!r.ok) throw new Error(r.status);
    const page = await r.json();
    const kind = list.dataset.kind;
    for (const it of page.items) list.append(kind === 'posts' ? post(it) : kind === 'likes' ? liked(it) : follower(it));
    next = page.next; done = !next;
  } catch (e) { end.textContent = 'Could not load more.'; busy = false; return; }
  busy = false;
  if (done) { end.className = 'muted'; end.textContent = list.children.length ? '' : 'Nothing here yet.'; return; }
  if (end.getBoundingClientRect().top < innerHeight) more();
}
new IntersectionObserver(e => { if (e[0].isIntersecting) more(); }).observe(end);
"#;

#[derive(Deserialize)]
pub struct InteractQuery {
    uri: String,
}

/// `GET /authorize_interaction?uri=`: where another server sends someone who
/// typed their handle here to answer a post or follow an account. The bridge
/// holds no sessions: the page passes `uri` on to the client apps on the
/// visitor's own Freenet node, as `#fedi=<uri>`.
pub async fn interact(
    Query(q): Query<InteractQuery>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Response, Error> {
    let host = ap::request_host(&headers, &data.domain).to_owned();
    let look = look(&data, &host).await?;
    // Checked as the outbox command it becomes.
    let target = q.uri.trim().trim_start_matches("acct:");
    let (status, body) = match ap::follow_target(&data.domain, target) {
        Ok(target) => (
            StatusCode::OK,
            interact_body(&target, &data.client_apps),
        ),
        Err(_) => (
            StatusCode::BAD_REQUEST,
            "<section class=\"card\"><p class=\"muted\" style=\"margin:0\">That is not the address of a post or an account on another server.</p></section>".into(),
        ),
    };
    Ok((status, Html(shell(&host, &data.domain, &look, &body))).into_response())
}

fn interact_body(target: &str, apps: &[crate::ClientApp]) -> String {
    let shown = esc(target);
    let fragment: String = url::form_urlencoded::byte_serialize(target.as_bytes()).collect();
    let links: String = apps
        .iter()
        .map(|crate::ClientApp { name, path }| {
            // Checked at start (`portal::valid_app_path`): nothing to escape.
            let link = format!("http://127.0.0.1:7509{path}#fedi={fragment}");
            let name = match name {
                Some(name) => esc(name),
                // Only its id tells one unnamed app from another.
                None if apps.len() > 1 => {
                    let id = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                    format!("your app ({}…)", id.chars().take(8).collect::<String>())
                }
                None => "your app".into(),
            };
            format!("<p><a href=\"{link}\"><strong>Continue in {name}</strong></a></p>")
        })
        .collect();
    let next = if links.is_empty() {
        "<p>No app on this bridge can open it from here.</p>".to_owned()
    } else {
        format!(
            "{links}<p class=\"muted\" style=\"margin:0\">This opens the app on your own Freenet node, which must be running on this device. Nothing is sent until you confirm it there.</p>"
        )
    };
    format!(
        "<section class=\"card\"><div class=\"card-header\"><h2>Reply or follow from Freenet</h2></div><p style=\"overflow-wrap:anywhere\">{shown}</p>{next}</section>"
    )
}

fn esc(s: &str) -> String {
    ammonia::clean_text(s)
}

fn render(
    host: &str,
    domain: &str,
    look: &Look,
    accounts: &[Entry],
    subdomains: &[(String, Option<String>)],
    feed: bool,
) -> String {
    let mut body = String::new();
    if accounts.is_empty() && subdomains.is_empty() {
        body.push_str("<section class=\"card\"><p class=\"muted\" style=\"margin:0\">No accounts here yet.</p></section>");
    }
    if !accounts.is_empty() {
        body.push_str("<section class=\"card\"><div class=\"card-header\"><h2>Accounts</h2><span class=\"muted\">Search a handle in Mastodon or any fediverse app to follow it</span></div><ul class=\"list\">");
        for a in accounts {
            body.push_str(&format!(
                "<li><span><a href=\"/@{user}\"><strong>{}</strong></a>{}{}</span><span class=\"muted\">{} posts · <a href=\"/@{user}/followers\">{} followers</a></span></li>",
                esc(&a.handle),
                a.name
                    .as_deref()
                    .map(|n| format!(" <span class=\"muted\">· {}</span>", esc(n)))
                    .unwrap_or_default(),
                a.summary
                    .as_deref()
                    .map(|s| format!("<div class=\"muted\">{}</div>", ammonia::clean(s)))
                    .unwrap_or_default(),
                a.posts,
                a.followers,
                user = esc(&a.user),
            ));
        }
        body.push_str("</ul></section>");
    }
    if !subdomains.is_empty() {
        body.push_str("<section class=\"card\"><div class=\"card-header\"><h2>Subdomains</h2></div><ul class=\"list\">");
        for (sub, name) in subdomains {
            body.push_str(&format!(
                "<li><a href=\"{2}://{0}/\">{0}</a><span class=\"muted\">{1}</span></li>",
                esc(sub),
                name.as_deref().map(esc).unwrap_or_default(),
                ap::scheme(),
            ));
        }
        body.push_str("</ul></section>");
    }
    if feed {
        // Two tabs, by the URL's fragment: the feed loads once shown.
        body = format!(
            r##"<nav class="tabs"><a href="#accounts">Accounts</a><a href="#feed">Feed</a></nav>
<div id="tab-accounts">{body}</div>
<div id="tab-feed" hidden><section class="card"><ul class="list feed" id="items" data-api="/api/preview/feed" data-kind="posts"></ul><div id="end" class="loading"><span class="spinner"></span>Loading…</div></section></div>
<script>{RENDER_JS}{SCROLL_JS}
function tab() {{
  const f = location.hash === '#feed';
  document.getElementById('tab-feed').hidden = !f;
  document.getElementById('tab-accounts').hidden = f;
  for (const a of document.querySelectorAll('.tabs a')) a.classList.toggle('active', a.getAttribute('href') === (f ? '#feed' : '#accounts'));
}}
addEventListener('hashchange', tab); tab();
</script>"##
        );
    }
    let body = format!(
        r#"<div class="hero"><h1>{}</h1><p>{}</p></div>
{body}"#,
        fedlink_core::brand::HEADLINE,
        fedlink_core::brand::TAGLINE,
    );
    shell(host, domain, look, &body)
}

/// What every page around its body shows besides the host.
#[derive(Default)]
struct Look {
    /// Radica's colours on a mirrored Radica's subdomain.
    theme: Option<&'static str>,
    /// The portal on the visitor's own Freenet node, if the bridge has one.
    portal: Option<String>,
    /// The page's title, if not the host.
    title: Option<String>,
}

async fn look(data: &Ctx, host: &str) -> Result<Look, Error> {
    let portal = data.portal.is_some().then(|| {
        let a = crate::portal::addresses(&data.inbox_key.verifying_key());
        format!("http://127.0.0.1:7509{}", a.app_path)
    });
    let sub = host
        .strip_suffix(data.domain.as_str())
        .and_then(|h| h.strip_suffix('.'));
    let kind = match sub {
        Some(sub) => data
            .db
            .source(sub)
            .await?
            .and_then(|s| s.kind().map(str::to_owned)),
        None => None,
    };
    Ok(Look {
        theme: (kind.as_deref() == Some(clover_extract::kinds::RADICA_LOG)).then_some("radica"),
        portal,
        title: None,
    })
}

/// The page around `body`: top bar, development warning.
fn shell(host: &str, domain: &str, look: &Look, body: &str) -> String {
    let context = if host == domain {
        String::new()
    } else {
        format!(
            "<span class=\"context\"><a href=\"{2}://{0}/\" style=\"color:inherit\">{0}</a> / {1}</span>",
            esc(domain),
            esc(host),
            ap::scheme(),
        )
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<link rel="icon" href="{favicon}">
<style>{css}</style>
</head>
<body{theme}>
<header class="topbar"><span class="logo" aria-hidden="true">{logo}</span><span class="product">fedlink</span>{context}</header>
<main class="page">
{dev}
{body}
<p class="muted">Powered by <a href="https://github.com/free-network/fedlink">fedlink</a>.{portal}</p>
</main>
</body>
</html>
"#,
        title = esc(&look
            .title
            .clone()
            .unwrap_or_else(|| format!("fedlink · {host}"))),
        favicon = fedlink_core::brand::favicon(),
        // Built by the bridge from its own key: base58 only, nothing to escape.
        portal = look
            .portal
            .as_deref()
            .map(|u| format!(
                " · Configure your freenet fediverse connection <a href=\"{}\">here</a> (requires freenet)",
                u
            ))
            .unwrap_or_default(),
        theme = look
            .theme
            .map(|t| format!(" class=\"theme-{t}\""))
            .unwrap_or_default(),
        css = fedlink_core::brand::CSS,
        logo = fedlink_core::brand::LOGO_SVG,
        dev = if fedlink_core::brand::is_dev_domain(domain) {
            format!(
                r#"<div class="dev-warning" role="alert"><span class="icon" aria-hidden="true">!</span><div><strong>{}</strong>{}</div></div>"#,
                fedlink_core::brand::DEV_WARNING_TITLE,
                fedlink_core::brand::DEV_WARNING
            )
        } else {
            String::new()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts() {
        assert_eq!(excerpt("<p>a &amp; <b>b</b></p>\n<p>c</p>", 140), "a & b c");
        assert_eq!(excerpt("<p>abcdef</p>", 3), "abc…");
    }

    #[test]
    fn interactions_go_to_the_apps() {
        let app = |name: Option<&str>, path: &str| crate::ClientApp {
            name: name.map(Into::into),
            path: path.into(),
        };
        let radica = app(Some("Radica"), "/v1/contract/web/R/");
        let unnamed = app(None, "/v1/contract/web/S/");
        let html = interact_body(
            "https://m.example/@a/1?x=\"&y",
            std::slice::from_ref(&radica),
        );
        assert!(html.contains(
            r#"<a href="http://127.0.0.1:7509/v1/contract/web/R/#fedi=https%3A%2F%2Fm.example%2F%40a%2F1%3Fx%3D%22%26y"><strong>Continue in Radica</strong>"#
        ));
        assert!(!html.contains("x=\""));
        let one = interact_body("a@b.example", std::slice::from_ref(&unnamed));
        assert!(one.contains("Continue in your app<"));
        let two = interact_body("a@b.example", &[radica, unnamed]);
        assert!(two.contains("Continue in Radica<") && two.contains("Continue in your app (S…)<"));
        let odd = interact_body("a@b.example", &[app(Some("<b>"), "/v1/contract/web/R/")]);
        assert!(!odd.contains("<b>"));
        assert!(interact_body("a@b.example", &[]).contains("No app on this bridge"));
    }

    #[test]
    fn escapes() {
        let a = Entry {
            user: "a".into(),
            handle: "@a@b".into(),
            name: Some("<script>x</script>".into()),
            summary: Some("<p>hi</p><script>x</script>".into()),
            posts: 1,
            followers: 2,
            following: 0,
            likes: false,
            avatar: Some("ref\"><script>".into()),
            also_known_as: Vec::new(),
        };
        let profile = profile_body(&a, Tab::Posts);
        assert!(!profile.contains("Also known as"));
        let moved = profile_body(
            &Entry {
                also_known_as: vec![("https://m/u/a".into(), Some("@a<b>@m".into()))],
                ..a.clone()
            },
            Tab::Posts,
        );
        assert!(moved.contains("Also known as <a href="));
        assert!(moved.contains("&lt;b&gt;") && !moved.contains("<b>"));
        assert!(profile.contains(r#"src="&#47;media&#47;ref&quot;&gt;&lt;script&gt;""#));
        assert!(
            profile.contains(r#"<a href="/@a" aria-current="page"><strong>1</strong> posts</a>"#)
        );
        assert!(profile.contains("<strong>0</strong> following"));
        let plain = profile_body(
            &Entry {
                avatar: None,
                ..a.clone()
            },
            Tab::Posts,
        );
        assert!(plain.contains(r#"aria-hidden="true">&lt;</span>"#));
        let following = profile_body(
            &Entry {
                following: 3,
                likes: true,
                ..a.clone()
            },
            Tab::Following,
        );
        assert!(following.contains(
            r#"<a href="/@a/following" aria-current="page"><strong>3</strong> following</a>"#
        ));
        assert!(following.contains(r#"<a href="/@a/likes">likes</a>"#));
        assert!(following.contains(r#"data-api="/api/preview/a/following""#));
        let look = Look {
            theme: None,
            portal: Some("http://127.0.0.1:7509/v1/contract/web/P/".into()),
            title: None,
        };
        let html = render("b", "b", &look, &[a], &[("room.b".into(), None)], true);
        assert!(html.contains(r#"Configure your freenet fediverse connection <a href="http://127.0.0.1:7509/v1/contract/web/P/">here</a> (requires freenet)"#));
        assert!(!html.contains("<script>x"));
        assert!(html.contains(r##"href="#feed""##));
        assert!(html.contains("<p>hi</p>"));
        assert!(html.contains("https://room.b/"));
        assert!(html.contains(fedlink_core::brand::HEADLINE));
    }
}
