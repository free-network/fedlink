//! Reading the Freenet sources an account can post from, the same way in the
//! bridge (native) and in the portal (wasm, where a source is tested before
//! it is linked): a website's feed, an owner's outbox, a contract
//! clover-extract reads.

use anyhow::{Context, Result, bail};
use clover_extract::classify::{Resolved, classify};
pub use clover_extract::{Doc, DocKind, kinds};
use fedlink_core::{Command, OUTBOX, read};

/// A post found in a feed.
#[derive(Debug, Clone, PartialEq)]
pub struct FeedPost {
    pub id: String,
    /// HTML.
    pub content: String,
    pub url: Option<String>,
    /// Unix seconds.
    pub published: i64,
}

/// What a source test found: how many posts, and the newest few, as text.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub posts: usize,
    pub newest: Vec<String>,
}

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
            // Fans out to every author's feed (the bridge's `extract.rs`).
            | kinds::RADICA_LOG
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

/// The bytes of `path` inside a website contract's state (`[u64 BE len]
/// [metadata][u64 BE len][tar.xz]`, either website contract).
pub fn file_in_website(state: &[u8], path: &str) -> Result<Vec<u8>> {
    let want = path.trim_start_matches("./").trim_start_matches('/');
    clover_extract::website::read_file(state, want)?
        .with_context(|| format!("the website has no file {want}"))
}

/// The paths of the files in a website contract's state.
pub fn website_files(state: &[u8]) -> Result<Vec<String>> {
    let section = |at: usize| -> Result<(usize, usize)> {
        let len: [u8; 8] = state
            .get(at..at + 8)
            .and_then(|b| b.try_into().ok())
            .context("not a website: state too short")?;
        Ok((at + 8, usize::try_from(u64::from_be_bytes(len))?))
    };
    let (meta_at, meta_len) = section(0)?;
    let (web_at, web_len) = section(meta_at.checked_add(meta_len).context("bad length")?)?;
    let web = state
        .get(web_at..web_at.checked_add(web_len).context("bad length")?)
        .context("not a website: archive truncated")?;
    let mut tar = tar::Archive::new(lzma_rust2::XzReader::new(web, true));
    let mut files = Vec::new();
    for entry in tar.entries().context("reading the website archive")? {
        let entry = entry.context("reading the website archive")?;
        if entry.header().entry_type().is_file() {
            files.push(
                entry
                    .path()?
                    .to_string_lossy()
                    .trim_start_matches("./")
                    .to_string(),
            );
        }
    }
    Ok(files)
}

/// The files of a website that look like feeds (RSS, Atom, JSON Feed), each
/// tested as [`check_website`] would.
pub fn feeds_in_website(state: &[u8]) -> Result<Vec<(String, Result<Found>)>> {
    Ok(website_files(state)?
        .into_iter()
        .filter(|p| {
            let l = p.to_lowercase();
            l.ends_with(".xml") && !l.ends_with("sitemap.xml")
                || l.ends_with(".rss")
                || l.ends_with(".atom")
                || l.ends_with("feed.json")
        })
        .map(|p| {
            let found = check_website(state, &p);
            (p, found)
        })
        .collect())
}

/// Posts of an RSS, Atom or JSON feed.
pub fn parse_feed(bytes: &[u8]) -> Result<Vec<FeedPost>> {
    let feed = feed_rs::parser::parse(bytes).context("parsing the feed")?;
    Ok(feed
        .entries
        .into_iter()
        .filter_map(|e| {
            let body = e
                .content
                .and_then(|c| c.body)
                .or_else(|| e.summary.map(|s| s.content))
                .unwrap_or_default();
            let title = e.title.map(|t| t.content).filter(|t| !t.trim().is_empty());
            let content = match title {
                Some(t) => format!("<p><strong>{}</strong></p>{body}", escape(&t)),
                None if body.trim().is_empty() => return None,
                None => body,
            };
            Some(FeedPost {
                id: e.id,
                content,
                url: e.links.into_iter().next().map(|l| l.href),
                published: e
                    .published
                    .or(e.updated)
                    .map(|d| d.timestamp())
                    .unwrap_or(0),
            })
        })
        .collect())
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// HTML character references in text: numeric ones and the named ones feeds
/// use most. ponytail: other named references stay as they are.
fn decode(text: &str) -> String {
    const NAMED: &[(&str, &str)] = &[
        ("lt", "<"),
        ("gt", ">"),
        ("quot", "\""),
        ("apos", "'"),
        ("amp", "&"),
        ("nbsp", " "),
        ("ldquo", "\u{201c}"),
        ("rdquo", "\u{201d}"),
        ("lsquo", "\u{2018}"),
        ("rsquo", "\u{2019}"),
        ("hellip", "\u{2026}"),
        ("mdash", "\u{2014}"),
        ("ndash", "\u{2013}"),
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest
            .char_indices()
            .take(12)
            .find(|(_, c)| *c == ';')
            .map(|(i, _)| i)
        else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let num = name
            .strip_prefix("#x")
            .or_else(|| name.strip_prefix("#X"))
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
            .and_then(char::from_u32);
        match (num, NAMED.iter().find(|(n, _)| *n == name)) {
            (Some(c), _) => out.push(c),
            (None, Some((_, v))) => out.push_str(v),
            (None, None) => {
                out.push('&');
                rest = &rest[1..];
                continue;
            }
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Text of some HTML, shortened: what a test shows of a post.
fn snippet(html: &str) -> String {
    let mut text = String::new();
    let mut tag = false;
    for c in html.chars() {
        match c {
            '<' => tag = true,
            '>' => {
                tag = false;
                text.push(' ');
            }
            c if !tag => text.push(c),
            _ => {}
        }
    }
    let text = decode(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    match text.char_indices().nth(80) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text,
    }
}

/// A website's feed at `path`: it must parse and hold at least one post.
pub fn check_website(state: &[u8], path: &str) -> Result<Found> {
    let mut posts = parse_feed(&file_in_website(state, path)?)?;
    if posts.is_empty() {
        bail!("the feed {path} has no posts");
    }
    posts.sort_by_key(|p| std::cmp::Reverse(p.published));
    Ok(Found {
        posts: posts.len(),
        newest: posts.iter().take(3).map(|p| snippet(&p.content)).collect(),
    })
}

/// An owner's outbox. `None`: nothing posted yet, which is fine (the outbox
/// is made by the first post); otherwise it must be signed by `owner`.
pub fn check_outbox(state: Option<&[u8]>, owner: &str) -> Result<Found> {
    let key =
        fedlink_core::parse_key(owner).context("the owner key is not a base58 ed25519 key")?;
    let Some(state) = state else {
        return Ok(Found {
            posts: 0,
            newest: Vec::new(),
        });
    };
    let (_, log) = read::<Command>(state, &key, OUTBOX)
        .context("the outbox is not signed by this owner key")?;
    let posts: Vec<String> = log
        .entries
        .iter()
        .rev()
        .filter_map(|e| match &e.item {
            Command::Post { content, .. } => Some(snippet(content)),
            _ => None,
        })
        .collect();
    Ok(Found {
        posts: posts.len(),
        newest: posts.into_iter().take(3).collect(),
    })
}

/// The kind of contract `id` from its code hash (base58) and state, without
/// resolving app pointers (which only multi-user kinds need).
pub fn kind_of(id: &str, code_hash: &str, state: &[u8]) -> Result<String> {
    Ok(
        classify(id, code_hash, state, &Resolved::default(), || Ok(None))?
            .name()
            .into(),
    )
}

/// The posts clover-extract reads from a contract of `kind`: its docs
/// without profiles and without what their authors opted out of.
pub fn posts(
    kind: &str,
    id: &str,
    code_hash: &str,
    state: &[u8],
    params: &[u8],
) -> Result<Vec<Doc>> {
    Ok(
        clover_extract::read::read(kind, id, code_hash, state, params)?
            .into_iter()
            .filter(|d| d.kind != DocKind::Profile && !d.noindex)
            .collect(),
    )
}

/// A contract a portal user links: a kind users may link, with posts.
pub fn check_contract(
    id: &str,
    code_hash: &str,
    state: &[u8],
    params: &[u8],
) -> Result<(String, Found)> {
    let kind = kind_of(id, code_hash, state)?;
    if is_index(&kind) {
        bail!("{kind} has many authors: ask the bridge's admin for it");
    }
    if !is_user_allowed(&kind) {
        bail!("{kind} contracts cannot be linked to an account");
    }
    let mut docs = posts(&kind, id, code_hash, state, params)?;
    if docs.is_empty() {
        bail!("no posts found in this {kind}");
    }
    docs.sort_by_key(|d| std::cmp::Reverse(d.ts));
    let newest = docs.iter().take(3).map(|d| snippet(&d.text)).collect();
    Ok((
        kind,
        Found {
            posts: docs.len(),
            newest,
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    /// A website state holding `files`, as the website contracts store it.
    pub fn website(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, path, *data).unwrap();
        }
        let raw = tar.into_inner().unwrap();
        let mut xz = Vec::new();
        xz2::read::XzEncoder::new(raw.as_slice(), 6)
            .read_to_end(&mut xz)
            .unwrap();
        let meta = b"meta";
        let mut state = (meta.len() as u64).to_be_bytes().to_vec();
        state.extend_from_slice(meta);
        state.extend_from_slice(&(xz.len() as u64).to_be_bytes());
        state.extend_from_slice(&xz);
        state
    }

    const ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Blog</title><id>urn:blog</id><updated>2026-11-30T10:00:00Z</updated>
  <entry>
    <title>Hello &amp; welcome</title><id>urn:post:1</id>
    <link href="http://127.0.0.1:7509/v1/contract/web/X/1.html"/>
    <published>2026-11-30T10:00:00Z</published><updated>2026-11-30T10:00:00Z</updated>
    <content type="html">&lt;p&gt;First post&lt;/p&gt;</content>
  </entry>
</feed>"#;

    #[test]
    fn feed_from_website() {
        let state = website(&[("index.html", b"<html/>"), ("./feed.xml", ATOM.as_bytes())]);
        let posts = parse_feed(&file_in_website(&state, "/feed.xml").unwrap()).unwrap();
        assert_eq!(
            posts,
            vec![FeedPost {
                id: "urn:post:1".into(),
                content: "<p><strong>Hello &amp; welcome</strong></p><p>First post</p>".into(),
                url: Some("http://127.0.0.1:7509/v1/contract/web/X/1.html".into()),
                published: 1_796_032_800,
            }]
        );
        assert!(file_in_website(&state, "missing.xml").is_err());
        assert!(file_in_website(&state[..10], "feed.xml").is_err());

        assert_eq!(
            website_files(&state).unwrap(),
            vec!["index.html", "feed.xml"]
        );
        let feeds = feeds_in_website(&state).unwrap();
        assert_eq!(feeds.len(), 1);
        assert_eq!(feeds[0].0, "feed.xml");
        assert!(feeds[0].1.is_ok());
        let found = check_website(&state, "feed.xml").unwrap();
        assert_eq!(
            found,
            Found {
                posts: 1,
                newest: vec!["Hello & welcome First post".into()]
            }
        );
        let empty = website(&[(
            "feed.xml",
            br#"<feed xmlns="http://www.w3.org/2005/Atom"><id>x</id></feed>"#,
        )]);
        assert!(
            check_website(&empty, "feed.xml").is_err(),
            "a feed without posts fails"
        );
    }

    #[test]
    fn entities() {
        assert_eq!(decode("&äöüäöüäöü end"), "&äöüäöüäöü end", "multibyte text");
        assert_eq!(
            decode("a &ldquo;b&rdquo; &amp; c&#39;s &#x41; &bogus; & d"),
            "a \u{201c}b\u{201d} & c's A &bogus; & d"
        );
    }

    #[test]
    fn outboxes() {
        use ed25519_dalek::SigningKey;
        use fedlink_core::{Entry, Log, key_to_string, write};
        let owner = SigningKey::from_bytes(&[5; 32]);
        let vk = key_to_string(&owner.verifying_key());
        assert_eq!(
            check_outbox(None, &vk).unwrap().posts,
            0,
            "nothing posted yet"
        );
        assert!(check_outbox(None, "nope").is_err());
        let log = Log {
            entries: vec![Entry {
                id: "1".into(),
                at: 1,
                item: Command::Post {
                    content: "<p>Hi</p>".into(),
                    in_reply_to: None,
                },
            }],
        };
        let state = write(&log, &owner, OUTBOX, 1).unwrap();
        assert_eq!(
            check_outbox(Some(&state), &vk).unwrap(),
            Found {
                posts: 1,
                newest: vec!["Hi".into()]
            }
        );
        let other = key_to_string(&SigningKey::from_bytes(&[6; 32]).verifying_key());
        assert!(
            check_outbox(Some(&state), &other).is_err(),
            "another owner's outbox"
        );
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
