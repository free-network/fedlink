//! Images posts and profiles show, served at `/media/<ref>` so the fediverse
//! can fetch them.
//!
//! A ref is a media contract's id (its bytes stay on the node, fetched when
//! asked) or, for an inline `data:` image, the BLAKE3 hex of the URI (its
//! bytes are kept in the database). Only refs a post or avatar named are
//! served: the bridge is no open proxy to the network.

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
    format!("https://{domain}/media/{r}")
}

/// The MIME type and base64 bytes of an inline image URI.
fn inline(uri: &str) -> Option<(&str, &str)> {
    let (mime, b64) = uri.strip_prefix("data:")?.split_once(";base64,")?;
    mime.starts_with("image/").then_some((mime, b64))
}

/// The ref of one attachment (a media contract id or a `data:` image URI),
/// recorded so it is served. `None`: neither.
pub async fn add(db: &Db, raw: &str) -> Result<Option<String>> {
    if let Some(i) = inline(raw) {
        let r = blake3::hash(raw.as_bytes()).to_hex().to_string();
        db.add_media(&r, Some(i)).await?;
        return Ok(Some(r));
    }
    if ContractInstanceId::from_str(raw).is_err() {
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
    if inline(raw).is_some() {
        return Some(blake3::hash(raw.as_bytes()).to_hex().to_string());
    }
    ContractInstanceId::from_str(raw)
        .ok()
        .map(|_| raw.to_owned())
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
            Ok(clover_extract::media::image(&state).map(|(b, mime)| (mime, b)))
        }
    }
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
        assert_eq!(super::ref_of("https://x/y.png"), None);
    }
}
