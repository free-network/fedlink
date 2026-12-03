//! The bridge's public homepage: on the main domain its accounts and its
//! subdomains, on a subdomain that subdomain's accounts.

use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};

use crate::ap::{self, Error};
use crate::{Ctx, db};

/// One account on the page.
struct Entry {
    handle: String,
    name: Option<String>,
    summary: Option<String>,
    posts: i64,
    followers: i64,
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
                && (s.parent.as_deref() == Some(sub)
                    || s.config.name.ends_with(&suffix) && s.parent.is_none())
            {
                accounts.push(entry(&data, s).await?);
            }
        }
        // The group account first.
        accounts.sort_by_key(|e| !e.handle.starts_with(&format!("@{sub}@")));
    }
    if accounts.is_empty() && subdomains.is_empty() && host != domain {
        return Ok((StatusCode::NOT_FOUND, Html(render(host, domain, &[], &[]))).into_response());
    }
    Ok(Html(render(host, domain, &accounts, &subdomains)).into_response())
}

async fn entry(data: &Ctx, s: &db::Source) -> Result<Entry, Error> {
    let (followers, _, posts, _) = data.db.counts(&s.config.name).await?;
    Ok(Entry {
        handle: ap::handle(&data.domain, &s.config.name),
        name: s.config.display_name.clone(),
        summary: s.config.summary.clone(),
        posts,
        followers,
    })
}

fn esc(s: &str) -> String {
    ammonia::clean_text(s)
}

fn render(
    host: &str,
    domain: &str,
    accounts: &[Entry],
    subdomains: &[(String, Option<String>)],
) -> String {
    let mut body = String::new();
    if host != domain {
        body.push_str(&format!(
            "<p class=\"crumb\"><a href=\"https://{0}/\">{0}</a> / {1}</p>",
            esc(domain),
            esc(host)
        ));
    }
    if accounts.is_empty() && subdomains.is_empty() {
        body.push_str("<p class=\"muted\">No accounts here yet.</p>");
    }
    if !accounts.is_empty() {
        body.push_str("<h2>Accounts</h2><p class=\"muted\">Search a handle in Mastodon or any fediverse app to follow it.</p><ul class=\"accounts\">");
        for a in accounts {
            body.push_str(&format!(
                "<li><strong>{}</strong>{}<div class=\"muted\">{} posts · {} followers</div>{}</li>",
                esc(&a.handle),
                a.name
                    .as_deref()
                    .map(|n| format!(" · {}", esc(n)))
                    .unwrap_or_default(),
                a.posts,
                a.followers,
                a.summary
                    .as_deref()
                    .map(|s| format!("<div class=\"summary\">{}</div>", ammonia::clean(s)))
                    .unwrap_or_default(),
            ));
        }
        body.push_str("</ul>");
    }
    if !subdomains.is_empty() {
        body.push_str("<h2>Subdomains</h2><ul class=\"accounts\">");
        for (sub, name) in subdomains {
            body.push_str(&format!(
                "<li><a href=\"https://{0}/\">{0}</a>{1}</li>",
                esc(sub),
                name.as_deref()
                    .map(|n| format!(" · {}", esc(n)))
                    .unwrap_or_default()
            ));
        }
        body.push_str("</ul>");
    }
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>fedlink · {host}</title>
<link rel="icon" href="{favicon}">
<style>
body {{ font: 16px/1.5 system-ui, sans-serif; max-width: 44rem; margin: 2rem auto; padding: 0 1rem; color: #222; }}
h1 {{ margin: 0; }}
.brand {{ display: flex; align-items: center; gap: .8rem; }}
.logo {{ width: 56px; height: 56px; flex: none; }}
.logo svg {{ width: 100%; height: 100%; }}
.tag {{ font-size: 1.15rem; margin-top: .3rem; }}
.muted, .crumb {{ color: #666; }}
.accounts {{ list-style: none; padding: 0; }}
.accounts li {{ border: 1px solid #ddd; border-radius: 6px; padding: .6rem .8rem; margin: .5rem 0; }}
.summary {{ margin-top: .3rem; }}
a {{ color: #2a5db0; }}
@media (prefers-color-scheme: dark) {{ body {{ background: #161616; color: #ddd; }} .accounts li {{ border-color: #333; }} .muted, .crumb {{ color: #999; }} a {{ color: #7aa7f0; }} }}
</style>
</head>
<body>
<div class="brand"><div class="logo" aria-hidden="true">{logo}</div><h1>Feds? No, federation.</h1></div>
<p class="tag">Give your Freenet presence an ActivityPub (Mastodon-compatible) presence on the internet.</p>
{body}
<p class="muted">Powered by <a href="https://github.com/free-network/fedlink">fedlink</a>.</p>
</body>
</html>
"#,
        host = esc(host),
        favicon = fedlink_core::brand::favicon(),
        logo = fedlink_core::brand::LOGO_SVG,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes() {
        let a = Entry {
            handle: "@a@b".into(),
            name: Some("<script>x</script>".into()),
            summary: Some("<p>hi</p><script>x</script>".into()),
            posts: 1,
            followers: 2,
        };
        let html = render("b", "b", &[a], &[("room.b".into(), None)]);
        assert!(!html.contains("<script>"));
        assert!(html.contains("<p>hi</p>"));
        assert!(html.contains("https://room.b/"));
        assert!(html.contains("Feds? No, federation."));
    }
}
