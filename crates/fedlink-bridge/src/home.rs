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
    if accounts.is_empty() && subdomains.is_empty() {
        body.push_str("<section class=\"card\"><p class=\"muted\" style=\"margin:0\">No accounts here yet.</p></section>");
    }
    if !accounts.is_empty() {
        body.push_str("<section class=\"card\"><div class=\"card-header\"><h2>Accounts</h2><span class=\"muted\">Search a handle in Mastodon or any fediverse app to follow it</span></div><ul class=\"list\">");
        for a in accounts {
            body.push_str(&format!(
                "<li><span><strong>{}</strong>{}{}</span><span class=\"muted\">{} posts · {} followers</span></li>",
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
<body>
<header class="topbar"><span class="logo" aria-hidden="true">{logo}</span><span class="product">fedlink</span>{context}</header>
<main class="page">
{dev}
<div class="hero"><h1>{headline}</h1><p>{tagline}</p></div>
{body}
<p class="muted">Powered by <a href="https://github.com/free-network/fedlink">fedlink</a>.</p>
</main>
</body>
</html>
"#,
        host = esc(host),
        favicon = fedlink_core::brand::favicon(),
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
        assert!(html.contains("fedlink: Feds? No, federation!"));
    }
}
