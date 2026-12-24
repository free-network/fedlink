//! Copies on Freenet of the pictures in followed accounts' public posts.
//!
//! A Freenet app cannot load anything from outside its node (the node's CSP),
//! so the URL of a picture on its author's server is of no use to it. The
//! bridge fetches the picture, makes it fit Radica's media contract
//! (immutable, addressed by the picture's hash) and names that contract in
//! the inbox entry (`Attachment::contract`).

use std::io::Cursor;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use fedlink_core::{Attachment, Inbound};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, codecs::jpeg::JpegEncoder};
use reqwest::Client;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use tokio::sync::Semaphore;
use tracing::warn;
use url::{Host, Url};

use crate::App;

/// Radica's `media-contract`. Its hash is part of every picture's address:
/// never rebuild it.
const MEDIA_WASM: &[u8] = include_bytes!("../radica-media.wasm");
/// The largest state that contract takes.
const MAX_STATE: usize = 768 * 1024;
/// The largest picture fetched.
const MAX_FETCH: usize = 16 * 1024 * 1024;

/// Notes whose pictures are copied at once.
static SLOTS: Semaphore = Semaphore::const_new(2);

static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    let client = Client::builder()
        .timeout(Duration::from_secs(60))
        .redirect(Policy::custom(|a| {
            if a.previous().len() < 5 && allowed(a.url(), plain_http()) {
                a.follow()
            } else {
                a.stop()
            }
        }));
    let client = if plain_http() {
        client
    } else {
        client.dns_resolver(Arc::new(PublicOnly))
    };
    client.build().expect("HTTP client")
});

/// Debug mode: peers may be plain HTTP and on loopback.
fn plain_http() -> bool {
    crate::ap::scheme() == "http"
}

/// Whether to fetch `url`, which a stranger chose: HTTPS on the default port
/// of a named host ([`PublicOnly`] then checks its addresses).
fn allowed(url: &Url, plain_http: bool) -> bool {
    plain_http
        || (url.scheme() == "https"
            && url.port().is_none()
            && matches!(url.host(), Some(Host::Domain(_))))
}

/// Resolves names to public addresses only, so no URL reaches the bridge's
/// own network (its admin API, its node).
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|a| is_public(a.ip()))
                .collect();
            if addrs.is_empty() {
                return Err("no public address".into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let [first, second, ..] = a.octets();
            !(a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_broadcast()
                || a.is_documentation()
                || first == 0
                || first >= 224
                || (first == 100 && (64..128).contains(&second)))
        }
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(v4) => is_public(v4.into()),
            // Global unicast, but not 6to4, which embeds an IPv4 address.
            None => a.segments()[0] & 0xe000 == 0x2000 && a.segments()[0] != 0x2002,
        },
    }
}

/// Copies the pictures of note `ap` in the background, then names the copies
/// in every inbox that has it.
///
/// shortcut: a copy that fails, or is cut off by a restart, is only tried
/// again when the note is edited; keep a queue in the database if that shows.
pub fn spawn(app: Arc<App>, ap: String) {
    tokio::spawn(async move {
        let _slot = SLOTS.acquire().await;
        if let Err(e) = copy_note(&app, &ap).await {
            warn!(note = %ap, "copying its pictures: {e:#}");
        }
    });
}

async fn copy_note(app: &App, ap: &str) -> Result<()> {
    let Some(entry) = app.db.inbox_entry_of(ap).await? else {
        return Ok(()); // Deleted meanwhile.
    };
    let Inbound::Note { attachments, .. } = serde_json::from_str(&entry)? else {
        return Ok(());
    };
    let mut copied = Vec::new();
    for mut a in attachments {
        if a.contract.is_none() && may_be_image(&a) {
            match copy(app, &a.url).await {
                Ok(id) => a.contract = Some(id),
                Err(e) => warn!(url = %a.url, "picture not copied: {e:#}"),
            }
        }
        copied.push(a);
    }
    let changed = app
        .db
        .inbox_replace(ap, |old| {
            let mut entry: Inbound = serde_json::from_str(old).ok()?;
            let Inbound::Note { attachments, .. } = &mut entry else {
                return None;
            };
            keep_copies(&copied, attachments)
                .then(|| serde_json::to_string(&entry).ok())
                .flatten()
        })
        .await?;
    if changed {
        app.inbox_changed.notify_one();
    }
    Ok(())
}

/// Gives the attachments in `to` the copies those in `from` have of the same
/// URL; whether any was missing.
pub fn keep_copies(from: &[Attachment], to: &mut [Attachment]) -> bool {
    let mut changed = false;
    for a in to.iter_mut().filter(|a| a.contract.is_none()) {
        a.contract = from
            .iter()
            .find(|f| f.url == a.url && f.contract.is_some())
            .and_then(|f| f.contract.clone());
        changed |= a.contract.is_some();
    }
    changed
}

fn may_be_image(a: &Attachment) -> bool {
    a.media_type
        .as_deref()
        .is_none_or(|t| t.starts_with("image/"))
}

/// The id of the contract that now holds the picture at `url`.
async fn copy(app: &App, url: &str) -> Result<String> {
    let bytes = fetch(url).await?;
    let state = tokio::task::spawn_blocking(move || fit(bytes)).await??;
    let hash = blake3::hash(&state).as_bytes().to_vec();
    Ok(app
        .node
        .put(MEDIA_WASM, hash, state)
        .await?
        .id()
        .to_string())
}

async fn fetch(url: &str) -> Result<Vec<u8>> {
    let url = Url::parse(url)?;
    ensure!(allowed(&url, plain_http()), "not a public https URL");
    let mut res = CLIENT.get(url).send().await?;
    // A refused redirect is answered as the redirect itself.
    ensure!(res.status().is_success(), "answered {}", res.status());
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= MAX_FETCH, "too large");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The picture as it is when the contract takes it, else a smaller JPEG.
fn fit(bytes: Vec<u8>) -> Result<Vec<u8>> {
    let format = image::guess_format(&bytes)?;
    ensure!(
        matches!(
            format,
            ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::Gif | ImageFormat::WebP
        ),
        "{format:?} is not supported"
    );
    if bytes.len() <= MAX_STATE {
        return Ok(bytes);
    }
    let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder).context("decoding")?;
    img.apply_orientation(orientation);
    for side in [1600, 1200, 800, 400] {
        let small = if img.width().max(img.height()) > side {
            img.thumbnail(side, side)
        } else {
            img.clone()
        };
        // JPEG has no transparency: on white.
        let mut flat = image::RgbaImage::from_pixel(
            small.width(),
            small.height(),
            image::Rgba([255, 255, 255, 255]),
        );
        image::imageops::overlay(&mut flat, &small.to_rgba8(), 0, 0);
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(flat)
            .to_rgb8()
            .write_with_encoder(JpegEncoder::new_with_quality(&mut out, 82))?;
        if out.len() <= MAX_STATE {
            return Ok(out);
        }
    }
    bail!("still too large at 400 px")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_contract_is_radicas() {
        assert_eq!(
            blake3::hash(MEDIA_WASM).to_hex().to_string(),
            "393faa96c8109d08700643c3bc419266dce25a0f380db6e16ce4ee6a125d0762"
        );
    }

    #[test]
    fn only_public_urls() {
        let ok = |u: &str| allowed(&Url::parse(u).unwrap(), false);
        assert!(ok("https://files.example/a.png"));
        for u in [
            "http://files.example/a.png",
            "https://files.example:8443/a.png",
            "https://127.0.0.1/a.png",
            "https://[::1]/a.png",
            "https://2130706433/a.png",
        ] {
            assert!(!ok(u), "{u}");
        }
        for ip in ["1.1.1.1", "2606:4700::1111", "::ffff:1.1.1.1"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "192.168.1.1",
            "224.0.0.1",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "fc00::1",
            "fe80::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn names_of_private_addresses_do_not_resolve() {
        assert!(
            PublicOnly
                .resolve("localhost".parse().unwrap())
                .await
                .is_err()
        );
    }

    #[test]
    fn large_pictures_shrink_to_fit() {
        // Noise, so neither PNG nor JPEG compresses it much; half transparent.
        let mut x = 1u32;
        let img = image::RgbaImage::from_fn(2000, 1000, |_, _| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let [r, g, b, _] = x.to_be_bytes();
            image::Rgba([r, g, b, 128])
        });
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        assert!(png.len() > MAX_STATE);
        let out = fit(png).unwrap();
        assert!(out.len() <= MAX_STATE);
        assert_eq!(image::guess_format(&out).unwrap(), ImageFormat::Jpeg);
        let small = image::load_from_memory(&out).unwrap();
        assert_eq!(small.width(), 2 * small.height(), "keeps its shape");

        let mut png = Vec::new();
        image::RgbImage::new(4, 4)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        assert_eq!(
            fit(png.clone()).unwrap(),
            png,
            "small ones stay as they are"
        );
        assert!(fit(b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec()).is_err());
    }

    #[test]
    fn copies_follow_their_url() {
        let a = |url: &str, contract: Option<&str>| Attachment {
            url: url.into(),
            media_type: None,
            description: None,
            contract: contract.map(Into::into),
        };
        let from = [a("https://m/1", Some("c1")), a("https://m/2", None)];
        let mut to = [a("https://m/2", None), a("https://m/1", None)];
        assert!(keep_copies(&from, &mut to));
        assert_eq!(to[0].contract, None);
        assert_eq!(to[1].contract.as_deref(), Some("c1"));
        assert!(!keep_copies(&from, &mut to), "nothing new");
    }
}
