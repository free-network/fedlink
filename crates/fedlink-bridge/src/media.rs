//! Images posts and profiles show, served at `/media/<ref>` so the fediverse
//! can fetch them.
//!
//! A ref is a media contract's id (its bytes fetched from the node when first
//! asked for, then kept in the database: the contract cannot change) or, for
//! an inline `data:` image, the BLAKE3 hex of the URI (its bytes kept in the
//! database). Only refs a post or avatar names are served: the bridge is no
//! open proxy to the network. A link (`https://…`, or `freenet:<id>/<path>`
//! made a gateway link) is its own ref, fetched from where it points. Refs no
//! live post or avatar names any more are dropped ([`prune`]).

use std::str::FromStr;

use anyhow::Result;
use axum::extract::Path;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use freenet_stdlib::prelude::ContractInstanceId;
use tracing::warn;

use crate::Ctx;
use crate::db::Db;

/// Where the fediverse fetches ref `r`.
pub fn url(domain: &str, r: &str) -> String {
    if is_link(r) {
        r.to_owned()
    } else {
        format!("{}://{domain}/media/{r}", crate::ap::scheme())
    }
}

/// Where a page on this bridge shows ref `r` from.
pub fn path(r: &str) -> String {
    if is_link(r) {
        r.to_owned()
    } else {
        format!("/media/{r}")
    }
}

/// A contract instance id: base58 of 32 bytes.
fn is_contract_id(s: &str) -> bool {
    bs58::decode(s).into_vec().is_ok_and(|b| b.len() == 32)
}

fn is_link(r: &str) -> bool {
    r.starts_with("https://") || r.starts_with("http://")
}

/// An attachment that is a link: a web URL, or a page in a Freenet app (made
/// a gateway link).
fn link(raw: &str) -> Option<String> {
    if is_link(raw) {
        return Some(raw.to_owned());
    }
    let rest = raw.strip_prefix("freenet:")?;
    let (id, path) = rest.split_once('/').unwrap_or((rest, ""));
    is_contract_id(id).then_some(())?;
    Some(format!(
        "{}/v1/contract/web/{id}/{path}",
        crate::sync::GATEWAY
    ))
}

/// The MIME type and base64 bytes of an inline image URI.
fn inline(uri: &str) -> Option<(&str, &str)> {
    let (mime, b64) = uri.strip_prefix("data:")?.split_once(";base64,")?;
    mime.starts_with("image/").then_some((mime, b64))
}

/// The ref of one attachment (a media contract id or a `data:` image URI),
/// recorded so it is served. `None`: neither.
pub async fn add(db: &Db, raw: &str) -> Result<Option<String>> {
    if let Some(l) = link(raw) {
        return Ok(Some(l));
    }
    if let Some(i) = inline(raw) {
        let r = blake3::hash(raw.as_bytes()).to_hex().to_string();
        db.add_media(&r, Some(i)).await?;
        return Ok(Some(r));
    }
    if !is_contract_id(raw) {
        return Ok(None);
    }
    db.add_media(raw, None).await?;
    Ok(Some(raw.to_owned()))
}

/// The refs of `raw` attachments, recorded (see [`add`]).
pub async fn add_all(db: &Db, raw: &[String]) -> Result<Vec<String>> {
    let mut refs = Vec::new();
    for a in raw {
        refs.extend(add(db, a).await?);
    }
    Ok(refs)
}

/// The ref `raw` would get, without recording it.
pub fn ref_of(raw: &str) -> Option<String> {
    if let Some(l) = link(raw) {
        return Some(l);
    }
    if inline(raw).is_some() {
        return Some(blake3::hash(raw.as_bytes()).to_hex().to_string());
    }
    is_contract_id(raw).then(|| raw.to_owned())
}

/// `GET /media/<ref>`.
pub async fn serve(Path(r): Path<String>, data: Ctx) -> Response {
    match bytes(&data, &r).await {
        Ok(Some((mime, bytes))) => (
            [
                (header::CONTENT_TYPE, mime),
                // Content-addressed: a ref's bytes never change.
                (
                    header::CACHE_CONTROL,
                    "public, max-age=31536000, immutable".into(),
                ),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            warn!(media = %r, "not served: {e:#}");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

async fn bytes(data: &Ctx, r: &str) -> Result<Option<(String, Vec<u8>)>> {
    match data.db.media(r).await? {
        None => Ok(None),
        Some(Some((mime, b64))) => Ok(Some((
            mime,
            base64::engine::general_purpose::STANDARD.decode(b64)?,
        ))),
        Some(None) => {
            let id = ContractInstanceId::from_str(r).map_err(|e| anyhow::anyhow!("{r}: {e}"))?;
            let Some(state) = data.node.get(id).await? else {
                return Ok(None);
            };
            let Some((bytes, mime)) = clover_extract::media::image(&state) else {
                return Ok(None);
            };
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            data.db.keep_media(r, &mime, &b64).await?;
            Ok(Some((mime, bytes)))
        }
    }
}

/// Drops the media no live post or avatar names any more.
pub async fn prune(db: &Db) -> Result<u64> {
    let used = db.media_in_use().await?;
    db.remove_media_except(&used).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn refs() {
        let uri = "data:image/png;base64,AAAA";
        assert_eq!(super::inline(uri), Some(("image/png", "AAAA")));
        assert_eq!(super::inline("data:text/html;base64,AAAA"), None);
        assert_eq!(super::ref_of(uri).unwrap().len(), 64);
        let id = "9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm";
        assert_eq!(super::ref_of(id).as_deref(), Some(id));
        assert_eq!(
            super::ref_of("https://x/y.png").as_deref(),
            Some("https://x/y.png")
        );
        assert_eq!(super::ref_of("javascript:x"), None);
        assert_eq!(
            super::ref_of(&format!("freenet:{id}/gifs/a.gif")),
            Some(format!(
                "https://try.freenet.org/v1/contract/web/{id}/gifs/a.gif"
            ))
        );
        assert_eq!(super::ref_of("freenet:nope/a.gif"), None);
        assert_eq!(super::url("b", "https://x/y.png"), "https://x/y.png");
        assert_eq!(super::url("b", id), format!("https://b/media/{id}"));
        assert_eq!(super::path(id), format!("/media/{id}"));
    }
}
