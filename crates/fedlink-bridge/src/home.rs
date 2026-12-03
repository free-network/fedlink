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
struct Entry {
    /// The account's name on this host: its profile is `/@{user}`.
    user: String,
    handle: String,
    name: Option<String>,
    summary: Option<String>,
    posts: i64,
    followers: i64,
    /// A media ref (`/media/<ref>`).
    avatar: Option<String>,
}

pub async fn page(headers: HeaderMap, data: Ctx) -> Result<Response, Error> {
    let host = ap::request_host(&headers);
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
    } else if let Some(sub) = host
        .strip_suffix(domain.as_str())
        .and_then(|h| h.strip_suffix('.'))
        .filter(|s| fedlink_core::valid_account(s))
    {
        // An extracted contract's accounts, or a portal persona's.
        let suffix = format!(".{sub}");
        for s in &sources {
            if s.config.enabled
                && !s.disabled
                && (s.parent.as_deref() == Some(sub)
                    || s.config.name.ends_with(&suffix) && s.parent.is_none())
            {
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
            Html(render(host, domain, &look, &[], &[])),
        )
            .into_response());
    }
    Ok(Html(render(host, domain, &look, &accounts, &subdomains)).into_response())
}

async fn entry(data: &Ctx, s: &db::Source) -> Result<Entry, Error> {
    let (followers, _, posts, _) = data.db.counts(&s.config.name).await?;
    Ok(Entry {
        user: ap::account_host(&data.domain, &s.config.name).0,
        handle: ap::handle(&data.domain, &s.config.name),
        name: s.config.display_name.clone(),
        summary: s.config.summary.clone(),
        posts,
        followers,
        avatar: s.avatar.clone(),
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
    /// Its own page (`/@user/posts/<id>`).
    link: String,
    /// Who wrote it, where posts of several accounts are listed (a thread).
    by: Option<Author>,
}

#[derive(Serialize)]
pub struct Author {
    name: String,
    handle: String,
    profile: String,
}

#[derive(Serialize)]
pub struct ReplyPreview {
    /// The post answered (its ActivityPub id).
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
        format!("https://{account_host}{path}")
    }
}

/// The page of post `ap_id` of account `name`, linked from `host`.
fn post_link(data: &Ctx, host: &str, name: &str, ap_id: &str) -> String {
    let (user, account_host) = ap::account_host(&data.domain, name);
    let id = ap_id.rsplit('/').next().unwrap_or_default();
    href(host, &account_host, &format!("/@{user}/posts/{id}"))
}

/// A post as the preview pages show it, seen from `host`.
async fn preview(
    data: &Ctx,
    host: &str,
    name: &str,
    p: db::Post,
    with_author: bool,
) -> Result<PostPreview, Error> {
    let reply = match &p.in_reply_to {
        Some(r) => Some(reply_preview(data, host, r).await?),
        None => None,
    };
    let by = if with_author {
        let (user, account_host) = ap::account_host(&data.domain, name);
        let handle = ap::handle(&data.domain, name);
        let display = data
            .db
            .source(name)
            .await?
            .and_then(|s| s.config.display_name);
        Some(Author {
            name: display.unwrap_or_else(|| handle.clone()),
            profile: href(host, &account_host, &format!("/@{user}")),
            handle,
        })
    } else {
        None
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
            .map(|r| format!("/media/{r}"))
            .collect(),
        reply,
        by,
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

/// `GET /api/preview/:user/posts`: newest first.
pub async fn posts_api(
    Path(user): Path<String>,
    Query(q): Query<Cursor>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Json<Page<PostPreview>>, Error> {
    let source = ap::requested(&data, &headers, &user).await?;
    // Cursor: "published:ap_id" of the last post shown.
    let before = q
        .cursor
        .as_deref()
        .and_then(|c| c.split_once(':'))
        .and_then(|(at, id)| Some((at.parse().ok()?, id)));
    let posts = data
        .db
        .posts_page(&source.config.name, before, PAGE)
        .await?;
    let next = (posts.len() as i64 == PAGE)
        .then(|| posts.last().map(|p| format!("{}:{}", p.published, p.ap_id)))
        .flatten();
    let host = ap::request_host(&headers).to_owned();
    let mut items = Vec::with_capacity(posts.len());
    for p in posts {
        items.push(preview(&data, &host, &source.config.name, p, false).await?);
    }
    Ok(Json(Page { items, next }))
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
    profile_page(user, headers, data, false).await
}

/// `GET /@:user/followers`.
pub async fn followers(
    Path(user): Path<String>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Response, Error> {
    profile_page(user, headers, data, true).await
}

async fn profile_page(
    user: String,
    headers: HeaderMap,
    data: Ctx,
    followers: bool,
) -> Result<Response, Error> {
    // The route is `/:user`: profiles are only the "@user" paths.
    let host = ap::request_host(&headers).to_owned();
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
    let look = look(&data, &host).await?;
    Ok(Html(shell(
        &host,
        &data.domain,
        &look,
        &profile_body(&e, followers),
    ))
    .into_response())
}

/// `GET /@:user/posts/:id`: one post, what it answers (linked) and the
/// replies to it, so a thread can be walked both ways.
pub async fn post_page(
    Path((user, id)): Path<(String, String)>,
    headers: HeaderMap,
    data: Ctx,
) -> Result<Response, Error> {
    let host = ap::request_host(&headers).to_owned();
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
    let main = preview(&data, &host, &name, p, true).await?;
    let mut shown = Vec::with_capacity(replies.len());
    for (n, r) in replies {
        shown.push(preview(&data, &host, &n, r, true).await?);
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

fn profile_body(e: &Entry, followers: bool) -> String {
    let user = esc(&e.user);
    let (title, api) = if followers {
        ("Followers", format!("/api/preview/{user}/followers"))
    } else {
        ("Posts", format!("/api/preview/{user}/posts"))
    };
    let tabs = if followers {
        format!(
            "<a href=\"/@{user}\">{} posts</a> · <strong>{} followers</strong>",
            e.posts, e.followers
        )
    } else {
        format!(
            "<strong>{} posts</strong> · <a href=\"/@{user}/followers\">{} followers</a>",
            e.posts, e.followers
        )
    };
    format!(
        r#"<section class="card"><div class="card-header"><div class="title">{avatar}<div><h2>{name}</h2><span class="muted">{handle}</span></div></div><span class="muted">{tabs}</span></div>{summary}<p class="muted" style="margin:.5rem 0 0">Search <strong>{handle}</strong> in Mastodon or any fediverse app to follow it. <a href="/">All accounts</a></p></section>
<section class="card"><div class="card-header"><h2>{title}</h2></div><ul class="list feed" id="items" data-api="{api}" data-kind="{kind}"></ul><div id="end" class="loading"><span class="spinner"></span>Loading…</div></section>
<script>{RENDER_JS}{SCROLL_JS}</script>"#,
        name = e.name.as_deref().map(esc).unwrap_or_else(|| user.clone()),
        handle = esc(&e.handle),
        summary = e
            .summary
            .as_deref()
            .map(|s| format!("<div>{}</div>", ammonia::clean(s)))
            .unwrap_or_default(),
        kind = if followers { "followers" } else { "posts" },
        avatar = e
            .avatar
            .as_deref()
            .map(|r| format!(r#"<img class="avatar" src="/media/{}" alt="">"#, esc(r)))
            .unwrap_or_default(),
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
function post(p) {
  const li = el('li'), body = el('div', 'post');
  if (p.by) {
    const who = el('div', 'by'), a = el('a', null, p.by.name);
    a.href = p.by.profile;
    who.append(a, ' ', el('span', 'muted', p.by.handle));
    li.append(who);
  }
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
  if (p.sensitive) { const d = el('details'); d.append(el('summary', null, 'Sensitive content'), body); li.append(d); } else li.append(body);
  const meta = el('div', 'muted');
  const when = new Date(p.published * 1000).toLocaleString();
  const a = el('a', null, when);
  a.href = p.link;
  meta.append(a);
  if (p.url) { const o = el('a', null, 'original'); o.href = p.url; o.rel = 'nofollow noopener'; meta.append(' \u00b7 ', o); }
  li.append(meta);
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
    for (const it of page.items) list.append(list.dataset.kind === 'posts' ? post(it) : follower(it));
    next = page.next; done = !next;
  } catch (e) { end.textContent = 'Could not load more.'; busy = false; return; }
  busy = false;
  if (done) { end.className = 'muted'; end.textContent = list.children.length ? '' : 'Nothing here yet.'; return; }
  if (end.getBoundingClientRect().top < innerHeight) more();
}
new IntersectionObserver(e => { if (e[0].isIntersecting) more(); }).observe(end);
"#;

fn esc(s: &str) -> String {
    ammonia::clean_text(s)
}

fn render(
    host: &str,
    domain: &str,
    look: &Look,
    accounts: &[Entry],
    subdomains: &[(String, Option<String>)],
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
                "<li><a href=\"https://{0}/\">{0}</a><span class=\"muted\">{1}</span></li>",
                esc(sub),
                name.as_deref().map(esc).unwrap_or_default()
            ));
        }
        body.push_str("</ul></section>");
    }
    shell(host, domain, look, &body)
}

/// The page around `body`: top bar, development warning, headline.
/// What every page around its body shows besides the host.
#[derive(Default)]
struct Look {
    /// Radica's colours on a mirrored Radica's subdomain.
    theme: Option<&'static str>,
    /// The portal on the visitor's own Freenet node, if the bridge has one.
    portal: Option<String>,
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
    })
}

fn shell(host: &str, domain: &str, look: &Look, body: &str) -> String {
    let context = if host == domain {
        String::new()
    } else {
        format!(
            "<span class=\"context\"><a href=\"https://{0}/\" style=\"color:inherit\">{0}</a> / {1}</span>",
            esc(domain),
            esc(host)
        )
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>fedlink · {host}</title>
<link rel="icon" href="{favicon}">
<style>{css}</style>
</head>
<body{theme}>
<header class="topbar"><span class="logo" aria-hidden="true">{logo}</span><span class="product">fedlink</span>{context}</header>
<main class="page">
{dev}
<div class="hero"><h1>{headline}</h1><p>{tagline}</p></div>
{body}
<p class="muted">Powered by <a href="https://github.com/free-network/fedlink">fedlink</a>.{portal}</p>
</main>
</body>
</html>
"#,
        host = esc(host),
        favicon = fedlink_core::brand::favicon(),
        // Built by the bridge from its own key: base58 only, nothing to escape.
        portal = look
            .portal
            .as_deref()
            .map(|u| format!(
                " · <a href=\"{}\">Configure your freenet fediverse connection here</a> (requires freenet)",
                u
            ))
            .unwrap_or_default(),
        theme = look
            .theme
            .map(|t| format!(" class=\"theme-{t}\""))
            .unwrap_or_default(),
        css = fedlink_core::brand::CSS,
        logo = fedlink_core::brand::LOGO_SVG,
        headline = fedlink_core::brand::HEADLINE,
        tagline = fedlink_core::brand::TAGLINE,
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
    fn escapes() {
        let a = Entry {
            user: "a".into(),
            handle: "@a@b".into(),
            name: Some("<script>x</script>".into()),
            summary: Some("<p>hi</p><script>x</script>".into()),
            posts: 1,
            followers: 2,
            avatar: Some("ref\"><script>".into()),
        };
        let profile = profile_body(&a, false);
        assert!(profile.contains(r#"src="/media/ref&quot;&gt;&lt;script&gt;""#));
        let look = Look {
            theme: None,
            portal: Some("http://127.0.0.1:7509/v1/contract/web/P/".into()),
        };
        let html = render("b", "b", &look, &[a], &[("room.b".into(), None)]);
        assert!(html.contains(r#"<a href="http://127.0.0.1:7509/v1/contract/web/P/">Configure your freenet fediverse connection here</a> (requires freenet)"#));
        assert!(!html.contains("<script>"));
        assert!(html.contains("<p>hi</p>"));
        assert!(html.contains("https://room.b/"));
        assert!(html.contains(fedlink_core::brand::HEADLINE));
    }
}
