//! Level 0: posts read from a Freenet website's own feed file.
//!
//! Website state (freenet's built-in website contract and freenet-shared's
//! web-container-contract alike): `[u64 BE len][metadata][u64 BE len][tar.xz]`.
//! The node checked the signature already; only the archive is read here.

use std::io::Read;

use anyhow::{Context, Result, bail};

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

/// The bytes of `path` inside a website contract's state.
pub fn file_in_website(state: &[u8], path: &str) -> Result<Vec<u8>> {
    let archive = web_section(state)?;
    let want = path.trim_start_matches("./").trim_start_matches('/');
    let mut tar = tar::Archive::new(xz2::read::XzDecoder::new(archive));
    for entry in tar.entries().context("reading the website archive")? {
        let mut entry = entry.context("reading the website archive")?;
        let name = entry
            .path()?
            .to_string_lossy()
            .trim_start_matches("./")
            .to_string();
        if name == want {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            return Ok(bytes);
        }
    }
    bail!("the website has no file {want}")
}

fn web_section(state: &[u8]) -> Result<&[u8]> {
    let take = |at: usize| -> Result<(usize, usize)> {
        let len: [u8; 8] = state
            .get(at..at + 8)
            .and_then(|b| b.try_into().ok())
            .context("website state is truncated")?;
        let len = usize::try_from(u64::from_be_bytes(len)).context("website section too large")?;
        Ok((at + 8, len))
    };
    let (meta_at, meta_len) = take(0)?;
    let (web_at, web_len) = take(
        meta_at
            .checked_add(meta_len)
            .context("bad metadata length")?,
    )?;
    state
        .get(web_at..web_at.checked_add(web_len).context("bad archive length")?)
        .context("website state is truncated")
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

#[cfg(test)]
pub(crate) mod tests {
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

    pub const ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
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
        let feed = file_in_website(&state, "/feed.xml").unwrap();
        let posts = parse_feed(&feed).unwrap();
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
    }
}
