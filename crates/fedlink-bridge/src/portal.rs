//! The portal (see `fedlink_core::portal`): the bridge publishes the portal
//! page, its meta contract and the pointer to it; reads the registrations of
//! badge holders; carries out their requests; and answers in their response
//! shards.
//!
//! Requests that give someone a new name (a subdomain, an account, a claimed
//! author account) wait for the admin unless the admin turned approvals off.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use activitypub_federation::config::FederationConfig;
use activitypub_federation::http_signatures::generate_actor_keypair;
use anyhow::{Context, Result};
use chrono::Utc;
use ed25519_dalek::{SigningKey, VerifyingKey};
use fedlink_core::admin::SourceConfig;
use fedlink_core::portal::{
    Answer, BAN, Config, DEVICES, Device, Following, MetaState, Outcome, OwnedAccount,
    PersonaState, REQUESTS, Registration, Request, SUBDOMAIN, Sealed, SignedConfig, SourceSpec,
    account_entry, meta_params, meta_pointer_params, meta_pointer_state, responses_name,
};
use fedlink_core::{Entry, Log, contract_key, key_to_string, parse_key};
use freenet_stdlib::prelude::{ContractCode, ContractInstanceId, Parameters};
use serde::Serialize;
use tracing::{info, warn};
use viso_auth::{POH_ISSUERS, Proof};

use crate::{App, Ctx, ap, db};
use fedlink_core::admin::ApprovalMode;

/// The meta contract code; rebuilt on purpose only (scripts/build-meta-wasm.sh).
const META_WASM: &[u8] = include_bytes!("../../fedlink-meta-contract/fedlink_meta_contract.wasm");
/// freenet-migrate's frozen pointer contract.
const POINTER_WASM: &[u8] = include_bytes!("../pointer-v1.wasm");
/// freenet-shared's web container contract, fixed so the portal keeps its address.
const WEB_WASM: &[u8] = include_bytes!("../web-container-contract.wasm");
/// Suffix of the portal's web container parameters (after the bridge key).
const WEB_SALT: &[u8] = b"fedlink-portal";

/// Where the portal lives, all derived from the bridge key.
pub struct Addresses {
    pub app_path: String,
    pub meta_params: Vec<u8>,
    pub meta: ContractInstanceId,
}

fn web_params(bridge: &VerifyingKey) -> Vec<u8> {
    let mut p = bridge.to_bytes().to_vec();
    p.extend_from_slice(WEB_SALT);
    p
}

fn instance(code: &[u8], params: &[u8]) -> ContractInstanceId {
    ContractInstanceId::from_params_and_code(
        Parameters::from(params.to_vec()),
        ContractCode::from(code.to_vec()),
    )
}

pub fn addresses(bridge: &VerifyingKey) -> Addresses {
    let web = instance(WEB_WASM, &web_params(bridge));
    let app_path = format!("/v1/contract/web/{web}/");
    let meta_params = meta_params(bridge, &app_path);
    let meta = instance(META_WASM, &meta_params);
    Addresses {
        app_path,
        meta_params,
        meta,
    }
}

/// One meta contract instance: the portal's (`app: None`) or a client
/// app's (`client_apps`, e.g. Radica's path). Same code, the app's path in
/// its parameters, so registrations certified for that app are admitted.
pub struct Meta {
    pub app: Option<String>,
    pub params: Vec<u8>,
    pub id: ContractInstanceId,
}

/// Every meta contract instance the bridge keeps: the portal's first.
pub fn metas(app: &App) -> Vec<Meta> {
    let bridge = app.inbox_key.verifying_key();
    let a = addresses(&bridge);
    let mut out = vec![Meta {
        app: None,
        params: a.meta_params,
        id: a.meta,
    }];
    for crate::ClientApp { path, .. } in &app.client_apps {
        let params = meta_params(&bridge, path);
        out.push(Meta {
            app: Some(path.clone()),
            id: instance(META_WASM, &params),
            params,
        });
    }
    out
}

/// Whether `path` is an app path a client app's meta contract can name:
/// `/v1/contract/web/<base58 id>/`.
pub fn valid_app_path(path: &str) -> bool {
    use std::str::FromStr;
    path.strip_prefix("/v1/contract/web/")
        .and_then(|rest| rest.strip_suffix('/'))
        .is_some_and(|id| ContractInstanceId::from_str(id).is_ok())
}

/// The contracts to watch: the meta contracts and every app key's requests
/// (what devices write for an account is its source's: `sync::source_ids`).
pub async fn watched(app: &App) -> Result<Vec<ContractInstanceId>> {
    let mut ids: Vec<ContractInstanceId> = metas(app).iter().map(|m| m.id).collect();
    for (app_key, ..) in app.db.app_keys().await? {
        ids.push(*contract_key(&parse_key(&app_key)?, REQUESTS).id());
    }
    Ok(ids)
}

/// How new subdomains and accounts are approved. (An earlier bridge's
/// on/off switch reads as allow/manual.)
pub async fn approval_mode(db: &db::Db) -> Result<ApprovalMode> {
    Ok(match db.setting("approval_mode").await?.as_deref() {
        Some(m) => serde_json::from_value(serde_json::Value::from(m)).unwrap_or_default(),
        None if db.setting("auto_approve").await?.as_deref() == Some("1") => ApprovalMode::Allow,
        None => ApprovalMode::Manual,
    })
}

pub async fn set_approval_mode(db: &db::Db, mode: ApprovalMode) -> Result<()> {
    let v = serde_json::to_value(mode)?;
    db.set_setting("approval_mode", v.as_str().unwrap_or("manual"))
        .await
}

/// The fields of a request moderation reads; `None` for requests it does not.
fn moderated_fields(r: &Request) -> Option<Vec<(&'static str, String)>> {
    match r {
        Request::ClaimSubdomain { name } => Some(vec![("subdomain name", name.clone())]),
        Request::CreateAccount {
            name,
            display_name,
            summary,
            ..
        } => Some(
            [
                ("account name", Some(name.clone())),
                ("display name", display_name.clone()),
                ("profile text", summary.clone()),
            ]
            .into_iter()
            .filter_map(|(l, v)| Some((l, v?)))
            .collect(),
        ),
        _ => None,
    }
}

/// What becomes of a request that needs approval, by the approval mode.
async fn approve(app: &App, persona: &str, req: &Request) -> Result<Outcome> {
    match approval_mode(&app.db).await? {
        ApprovalMode::Allow => execute(app, persona, req).await,
        ApprovalMode::Manual => Ok(Outcome::Pending),
        ApprovalMode::Llm => {
            let (Some(m), Some(fields)) = (&app.moderator, moderated_fields(req)) else {
                // No model configured: the admin decides.
                return Ok(Outcome::Pending);
            };
            let fields: Vec<(&str, &str)> = fields.iter().map(|(l, v)| (*l, v.as_str())).collect();
            Ok(match m.check(&fields).await {
                Some(v) if v.ok => execute(app, persona, req).await?,
                Some(v) => Outcome::Moderated { reason: v.reason },
                // No verdict: appealed by the bridge itself, for the admin.
                None => Outcome::Appealed {
                    reason: "automatic moderation reached no verdict".into(),
                    appeal: String::new(),
                    by_system: true,
                },
            })
        }
    }
}

/// An appeal of a request moderation declined: it goes to the admin.
async fn appeal(app: &App, persona: &str, request: &str, text: &str) -> Result<Outcome> {
    for r in app.db.requests_of_persona(persona).await? {
        if r.id != request {
            continue;
        }
        return Ok(match serde_json::from_str::<Outcome>(&r.outcome) {
            Ok(Outcome::Moderated { reason }) => {
                let appealed = Outcome::Appealed {
                    reason,
                    appeal: text.trim().chars().take(1000).collect(),
                    by_system: false,
                };
                app.db
                    .set_outcome(&r.app_key, &r.id, &serde_json::to_string(&appealed)?)
                    .await?;
                app.db.touch_persona(persona).await?;
                Outcome::Done {
                    detail: "appealed: the admin will look at it".into(),
                }
            }
            _ => Outcome::Rejected {
                reason: "only a request automatic moderation declined can be appealed".into(),
            },
        });
    }
    Ok(Outcome::Rejected {
        reason: "no such request".into(),
    })
}

/// How often the portal reads registrations and requests unprompted: the
/// node may miss an update to the meta contract or a request log.
const POLL: Duration = Duration::from_secs(30);

/// Handles the portal apart from the source sync, which may take minutes:
/// whenever a watched contract changes, and every [`POLL`].
///
/// ponytail: every round reads every app key's request log; batch or watch
/// per log if app keys grow into the thousands.
pub async fn portal_loop(federation: FederationConfig<Arc<App>>, dir: PathBuf) {
    let app = federation.to_request_data().app_data().clone();
    loop {
        // Fresh each round, as in `sync::run`: its fetch counter runs out.
        if let Err(e) = sync(&federation.to_request_data(), &dir).await {
            warn!("portal: {e:#}");
        }
        app.inbox_changed.notify_one();
        tokio::select! {
            _ = tokio::time::sleep(POLL) => {}
            _ = app.portal_now.notified() => {}
        }
    }
}

/// Publishes what changed, reads new registrations and requests.
pub async fn sync(data: &Ctx, dir: &Path) -> Result<()> {
    publish(data, dir).await?;
    registrations(data).await?;
    requests(data).await
}

async fn counter(db: &db::Db, k: &str) -> Result<i64> {
    Ok(db
        .setting(k)
        .await?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

/// The web container, the meta contract and the pointer, each only when changed.
async fn publish(app: &App, dir: &Path) -> Result<()> {
    let key = &app.inbox_key;
    let a = addresses(&key.verifying_key());
    let db = &app.db;

    // The page, with this bridge's settings baked in.
    let config = serde_json::json!({
        "bridge": key_to_string(&key.verifying_key()),
        "domain": app.domain,
    });
    let archive = archive(dir, &serde_json::to_vec(&config)?)?;
    let hash = blake3::hash(&archive).to_hex().to_string();
    if db.setting("portal_hash").await?.as_deref() != Some(hash.as_str()) {
        let version = counter(db, "portal_version").await? + 1;
        let state = web_state(key, version as u32, &archive)?;
        app.portal_node
            .put(WEB_WASM, web_params(&key.verifying_key()), state)
            .await?;
        db.set_setting("portal_version", &version.to_string())
            .await?;
        db.set_setting("portal_hash", &hash).await?;
        info!(url = %format!("http://127.0.0.1:7509{}", a.app_path), version, "portal published");
    }

    // The meta contract: config, plus every registration known (a new code
    // version starts empty).
    let config = Config {
        version: counter(db, "config_version").await? as u64,
        domain: app.domain.clone(),
        approvals: approval_mode(db).await? != ApprovalMode::Allow,
    };
    let meta_hash = blake3::hash(META_WASM).to_hex().to_string();
    let published = format!("{meta_hash}:{}", config.version);
    for m in metas(app) {
        let setting = match &m.app {
            None => "meta_published".to_owned(),
            Some(path) => format!("meta_published:{path}"),
        };
        if db.setting(&setting).await?.as_deref() == Some(published.as_str()) {
            continue;
        }
        let mut registrations = Vec::new();
        for r in db.registrations(m.app.as_deref()).await? {
            registrations.push(serde_json::from_str::<Registration>(&r)?);
        }
        let state = MetaState {
            config: SignedConfig::sign(config.clone(), key, &m.params),
            registrations,
        };
        app.portal_node
            .put(META_WASM, m.params.clone(), serde_json::to_vec(&state)?)
            .await?;
        db.set_setting(&setting, &published).await?;
        info!(meta = %m.id, app = ?m.app, "meta contract published");
        // Subscribe to it now that it exists.
        app.sources_changed.notify_one();
    }

    // The pointer to the meta contract code.
    if db.setting("pointer_hash").await?.as_deref() != Some(meta_hash.as_str()) {
        let version = counter(db, "pointer_version").await? + 1;
        let state = meta_pointer_state(key, version as u32, *blake3::hash(META_WASM).as_bytes());
        app.portal_node
            .put(
                POINTER_WASM,
                meta_pointer_params(&key.verifying_key()),
                state,
            )
            .await?;
        db.set_setting("pointer_version", &version.to_string())
            .await?;
        db.set_setting("pointer_hash", &meta_hash).await?;
        info!(version, "meta pointer published");
    }
    Ok(())
}

/// The portal's files plus `config.json`, as the tar.xz a web container
/// holds. Reproducible: sorted, no times or owners, so unchanged files do
/// not publish a new version.
fn archive(dir: &Path, config: &[u8]) -> Result<Vec<u8>> {
    let mut files = Vec::new();
    collect(dir, dir, &mut files)?;
    files.push(("config.json".into(), config.to_vec()));
    files.sort();
    let mut tar = tar::Builder::new(Vec::new());
    for (path, bytes) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(0);
        h.set_cksum();
        tar.append_data(&mut h, &path, bytes.as_slice())?;
    }
    let tar = tar.into_inner()?;
    let mut xz = xz2::write::XzEncoder::new(Vec::new(), 6);
    xz.write_all(&tar)?;
    Ok(xz.finish()?)
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            collect(root, &path, out)?;
        } else {
            let rel = path.strip_prefix(root)?;
            // Forward slashes inside the archive on every OS.
            let name = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push((name, std::fs::read(&path)?));
        }
    }
    Ok(())
}

/// freenet-shared's web container state: `[u64 len][CBOR metadata][u64 len][archive]`,
/// the metadata signing `version_be ‖ archive`.
fn web_state(key: &SigningKey, version: u32, archive: &[u8]) -> Result<Vec<u8>> {
    use ed25519_dalek::Signer;
    #[derive(Serialize)]
    struct Metadata {
        version: u32,
        signature: ed25519_dalek::Signature,
    }
    let mut msg = version.to_be_bytes().to_vec();
    msg.extend_from_slice(archive);
    let mut meta = Vec::new();
    ciborium::into_writer(
        &Metadata {
            version,
            signature: key.sign(&msg),
        },
        &mut meta,
    )?;
    let mut state = (meta.len() as u64).to_be_bytes().to_vec();
    state.extend_from_slice(&meta);
    state.extend_from_slice(&(archive.len() as u64).to_be_bytes());
    state.extend_from_slice(archive);
    Ok(state)
}

/// Records the app keys registered in the meta contracts, each checked again here.
async fn registrations(app: &App) -> Result<()> {
    for m in metas(app) {
        if let Err(e) = registrations_in(app, &m).await {
            warn!(meta = %m.id, "reading registrations: {e:#}");
        }
    }
    Ok(())
}

async fn registrations_in(app: &App, m: &Meta) -> Result<()> {
    let Some(state) = app.portal_node.get(m.id).await? else {
        return Ok(());
    };
    let meta: MetaState = serde_json::from_slice(&state)?;
    for r in meta.registrations {
        let editor = match fedlink_meta_contract::check_registration(&r, &m.params, POH_ISSUERS) {
            Ok(e) => e,
            Err(e) => {
                warn!("skipping a registration: {e}");
                continue;
            }
        };
        // Empty: no badge (enough for anything but a subdomain).
        let proof = match editor.proof {
            Some(Proof::Poh { provider, key_id }) => format!("poh:{provider}:{key_id}"),
            Some(Proof::Ghostkey { fingerprint, .. }) => format!("ghostkey:{fingerprint}"),
            None => String::new(),
        };
        let app_key = key_to_string(&editor.app_key);
        let persona = key_to_string(&editor.persona);
        let now = Utc::now().timestamp();
        if app
            .db
            .add_app_key(
                &app_key,
                &persona,
                &proof,
                &serde_json::to_string(&r)?,
                m.app.as_deref(),
                now,
            )
            .await?
        {
            info!(persona, app_key, proof, "registered");
            app.sources_changed.notify_one();
            app.inbox_changed.notify_one();
        }
    }
    Ok(())
}

/// Reads every app key's request shard and handles what is new.
async fn requests(data: &Ctx) -> Result<()> {
    let app: &App = data;
    for (app_key, persona, _) in app.db.app_keys().await? {
        let vk = parse_key(&app_key)?;
        let log = match app.portal_node.read_log::<Sealed>(&vk, REQUESTS).await {
            Ok((_, log)) => log,
            Err(e) => {
                warn!(app_key, "reading requests: {e}");
                continue;
            }
        };
        for entry in log.entries {
            if app.db.has_request(&app_key, &entry.id).await? {
                continue;
            }
            let (request, outcome) = match entry.item.open::<Request>(&app.inbox_key, &vk) {
                Err(e) => (
                    "null".into(),
                    Outcome::Failed {
                        error: format!("unreadable request: {e}"),
                    },
                ),
                Ok(req) => {
                    let outcome = if let Some(reason) = refused(app, &persona, &req).await? {
                        Outcome::Rejected { reason }
                    } else if let Some(o) = device_request(app, &persona, &app_key, &req).await? {
                        o
                    } else if let Request::ClaimAuthor { handle } = &req {
                        claim(app, &persona, handle).await?
                    } else if let Request::ClaimOwnAuthor = &req {
                        claim_own(app, &persona).await?
                    } else if let Request::Appeal { request, text } = &req {
                        appeal(app, &persona, request, text).await?
                    } else if let Request::SetAliases { handle, aliases } = &req {
                        set_aliases(data, &persona, handle, aliases).await?
                    } else if needs_approval(&req) {
                        approve(app, &persona, &req).await?
                    } else {
                        execute(app, &persona, &req).await?
                    };
                    (serde_json::to_string(&req)?, outcome)
                }
            };
            info!(app_key, id = entry.id, ?outcome, "request");
            app.db
                .add_request(&db::PortalRequest {
                    app_key: app_key.clone(),
                    id: entry.id,
                    persona: persona.clone(),
                    request,
                    outcome: serde_json::to_string(&outcome)?,
                    at: entry.at as i64,
                })
                .await?;
            app.inbox_changed.notify_one();
        }
    }
    Ok(())
}

/// A request refused at once, before the admin sees it: a second subdomain
/// (subdomains are permanent), or one while another is still waiting.
/// Why a persona without a badge gets no subdomain.
pub const NO_BADGE: &str = "a subdomain needs a verified badge (GitHub, Google or a Freenet ghostkey) on your Viso persona: get one in Viso, then reload the portal";

async fn refused(app: &App, persona: &str, req: &Request) -> Result<Option<String>> {
    if let Some(reason) = app.db.persona(persona).await?.and_then(|p| p.banned) {
        return Ok(Some(format!("you are banned from this bridge: {reason}")));
    }
    if let Request::ClaimAuthor { handle } = req {
        return Ok(claimable(app, handle).await?.err());
    }
    let Request::ClaimSubdomain { name } = req else {
        return Ok(None);
    };
    // Refused at once, not after the admin's approval.
    if fedlink_core::reserved_subdomain(name) {
        return Ok(Some(format!(
            "{name}.{} is kept for the bridge itself",
            app.domain
        )));
    }
    let p = app.db.persona(persona).await?;
    if p.as_ref().is_none_or(|p| p.proof.is_empty()) {
        return Ok(Some(NO_BADGE.into()));
    }
    if let Some(sub) = p.and_then(|p| p.subdomain) {
        return Ok(Some(format!(
            "you have {sub}.{} already; subdomains are permanent",
            app.domain
        )));
    }
    for r in app.db.pending_requests().await? {
        if r.persona == persona
            && let Ok(Request::ClaimSubdomain { name }) = serde_json::from_str(&r.request)
        {
            return Ok(Some(format!(
                "you asked for {name}.{} already; wait for the admin",
                app.domain
            )));
        }
    }
    Ok(None)
}

/// Naming the sending device, or unlinking one of the persona's devices.
/// `None` for any other request.
async fn device_request(
    app: &App,
    persona: &str,
    app_key: &str,
    req: &Request,
) -> Result<Option<Outcome>> {
    Ok(match req {
        Request::NameDevice { name } => {
            let name = name.trim();
            Some(if name.is_empty() || name.chars().count() > 40 {
                Outcome::Rejected {
                    reason: "a device name is 1-40 characters".into(),
                }
            } else {
                app.db.name_device(app_key, name).await?;
                app.db.touch_persona(persona).await?;
                Outcome::Done {
                    detail: format!("this device is {name}"),
                }
            })
        }
        Request::UnlinkDevice { app_key: target } => {
            Some(if app.db.unlink(persona, target).await? {
                // Its posts and requests stop now; the others hear of it.
                app.db.touch_persona(persona).await?;
                app.sources_changed.notify_one();
                app.sync_all();
                Outcome::Done {
                    detail: "unlinked".into(),
                }
            } else {
                Outcome::Rejected {
                    reason: "not one of your devices".into(),
                }
            })
        }
        _ => None,
    })
}

/// Requests that give the persona a new name. (A claim needs a proof instead.)
pub fn needs_approval(r: &Request) -> bool {
    matches!(
        r,
        Request::ClaimSubdomain { .. } | Request::CreateAccount { .. }
    )
}

/// How long a claim waits for its proof post.
const PROOF_DAYS: i64 = 7;

/// The author account `handle` names, if it can be claimed.
async fn claimable(app: &App, handle: &str) -> Result<Result<db::Source, String>> {
    let Some(key) = account(&app.domain, handle) else {
        return Ok(Err(format!("{handle} is not an account of this bridge")));
    };
    Ok(match app.db.source(&key).await? {
        Some(s) if s.persona.is_some() => Err(format!("{handle} is claimed already")),
        Some(s) if s.parent.is_some() && s.author.is_some() => Ok(s),
        _ => Err(format!(
            "{handle} is not an author account of an extracted contract"
        )),
    })
}

/// Whether an extracted author is the persona itself: authors that are keys
/// (Radica's hex, asocial's and Freebird's base58) compared with the persona.
pub fn author_is_persona(author: &str, persona: &str) -> bool {
    let Ok(key) = parse_key(persona) else {
        return false;
    };
    author == persona || author.eq_ignore_ascii_case(&hex::encode(key.as_bytes()))
}

/// A claim: done at once when the author is the persona, else it waits for a
/// proof text, posted from the account, which [`check_proofs`] looks for.
async fn claim(app: &App, persona: &str, handle: &str) -> Result<Outcome> {
    let s = match claimable(app, handle).await? {
        Ok(s) => s,
        Err(reason) => return Ok(Outcome::Rejected { reason }),
    };
    if s.author
        .as_deref()
        .is_some_and(|a| author_is_persona(a, persona))
    {
        app.db.set_owner(&s.config.name, Some(persona)).await?;
        app.db.touch_persona(persona).await?;
        return Ok(Outcome::Done {
            detail: format!("claimed {handle}: its key is your persona's"),
        });
    }
    Ok(Outcome::AwaitingProof {
        text: format!(
            "fedlink-claim:{}",
            hex::encode(fedlink_core::node::random::<8>())
        ),
    })
}

/// Claims every author account whose author key is the persona's own
/// (`Request::ClaimOwnAuthor`): done at once, as such a claim needs no proof.
async fn claim_own(app: &App, persona: &str) -> Result<Outcome> {
    let mut claimed = Vec::new();
    let mut taken = Vec::new();
    for s in app.db.sources().await? {
        let mine = s.parent.is_some()
            && s.author
                .as_deref()
                .is_some_and(|a| author_is_persona(a, persona));
        if !mine {
            continue;
        }
        let handle = ap::handle(&app.domain, &s.config.name);
        match s.persona.as_deref() {
            Some(p) if p == persona => claimed.push(handle),
            Some(_) => taken.push(handle),
            None => {
                app.db.set_owner(&s.config.name, Some(persona)).await?;
                claimed.push(handle);
            }
        }
    }
    app.db.touch_persona(persona).await?;
    Ok(match (claimed.is_empty(), taken.is_empty()) {
        (false, _) => Outcome::Done {
            detail: claimed.join(", "),
        },
        (true, false) => Outcome::Rejected {
            reason: format!("{} is claimed already", taken.join(", ")),
        },
        (true, true) => Outcome::Rejected {
            reason: "no account of yours is mirrored here yet: the bridge makes one once it reads your posts".into(),
        },
    })
}

/// Looks for the proof posts of waiting claims in their accounts' contracts,
/// every few minutes. Claims without one after [`PROOF_DAYS`] fail.
pub async fn check_proofs(app: &App) -> Result<()> {
    let now = Utc::now().timestamp();
    // Each contract read once per round.
    let mut docs: HashMap<String, Vec<clover_extract::Doc>> = HashMap::new();
    for r in app.db.awaiting_proof().await? {
        let (Ok(Request::ClaimAuthor { handle }), Ok(Outcome::AwaitingProof { text })) = (
            serde_json::from_str::<Request>(&r.request),
            serde_json::from_str::<Outcome>(&r.outcome),
        ) else {
            continue;
        };
        let outcome = match claimable(app, &handle).await? {
            Err(reason) => Some(Outcome::Rejected { reason }),
            Ok(_) if now - r.at > PROOF_DAYS * 86_400 => Some(Outcome::Failed {
                error: format!("no proof was posted within {PROOF_DAYS} days"),
            }),
            Ok(s) => {
                let parent = s.parent.clone().expect("an author account");
                if !docs.contains_key(&parent) {
                    let Some(source) = app.db.source(&parent).await? else {
                        continue;
                    };
                    match crate::extract::docs(app, &source).await {
                        Ok(read) => {
                            docs.insert(parent.clone(), read.docs);
                        }
                        Err(e) => {
                            warn!(handle, "reading the contract for a proof: {e:#}");
                            continue;
                        }
                    }
                }
                let proven = docs[&parent]
                    .iter()
                    .any(|d| d.author == s.author && d.text.contains(&text));
                if proven {
                    app.db.set_owner(&s.config.name, Some(&r.persona)).await?;
                    Some(Outcome::Done {
                        detail: format!("claimed {handle}: proof found"),
                    })
                } else {
                    None
                }
            }
        };
        if let Some(o) = outcome {
            info!(handle, ?o, "claim");
            app.db
                .set_outcome(&r.app_key, &r.id, &serde_json::to_string(&o)?)
                .await?;
            app.db.touch_persona(&r.persona).await?;
            app.inbox_changed.notify_one();
        }
    }
    Ok(())
}

/// Runs [`check_proofs`] every five minutes.
pub async fn proof_loop(app: std::sync::Arc<App>) {
    loop {
        if let Err(e) = check_proofs(&app).await {
            warn!("checking claim proofs: {e:#}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(300)).await;
    }
}

/// The admin's decision on a pending request.
pub async fn decide(
    app: &App,
    app_key: &str,
    id: &str,
    approve: bool,
    reason: Option<String>,
) -> Result<bool> {
    let Some(r) = app.db.request(app_key, id).await? else {
        return Ok(false);
    };
    let outcome = if approve {
        let req: Request = serde_json::from_str(&r.request)?;
        execute(app, &r.persona, &req).await?
    } else {
        Outcome::Rejected {
            reason: reason.unwrap_or_else(|| "declined by the admin".into()),
        }
    };
    app.db
        .set_outcome(app_key, id, &serde_json::to_string(&outcome)?)
        .await?;
    app.db.touch_persona(&r.persona).await?;
    app.inbox_changed.notify_one();
    Ok(true)
}

/// Carries out a request for `persona`. A request the persona may not make
/// is rejected; only storage and node failures are errors (and retried).
pub async fn execute(app: &App, persona: &str, req: &Request) -> Result<Outcome> {
    let result = run(app, persona, req).await?;
    app.db.touch_persona(persona).await?;
    app.sources_changed.notify_one();
    app.sync_all();
    Ok(match result {
        Ok(detail) => Outcome::Done { detail },
        Err(reason) => Outcome::Rejected { reason },
    })
}

/// What a request came to: a detail, or why it was refused.
type Verdict = Result<String, String>;

async fn run(app: &App, persona: &str, req: &Request) -> Result<Verdict> {
    let db = &app.db;
    let domain = &app.domain;
    let me = db.persona(persona).await?.context("unknown persona")?;
    Ok(match req {
        Request::ClaimSubdomain { name } => {
            if let Some(s) = &me.subdomain {
                return Ok(Err(format!(
                    "you have {s}.{domain} already; subdomains are permanent"
                )));
            }
            if !fedlink_core::valid_account(name) {
                return Ok(Err(
                    "a subdomain is 1-30 characters of a-z, 0-9 and _".into()
                ));
            }
            if fedlink_core::reserved_subdomain(name) {
                return Ok(Err(format!(
                    "{name}.{domain} is kept for the bridge itself"
                )));
            }
            if db.persona_of_subdomain(name).await?.is_some() || db.source(name).await?.is_some() {
                return Ok(Err(format!("{name}.{domain} is taken")));
            }
            db.set_subdomain(persona, name).await?;
            Ok(format!("{name}.{domain}"))
        }
        Request::CreateAccount {
            name,
            display_name,
            summary,
            sources,
        } => {
            let Some(sub) = &me.subdomain else {
                return Ok(Err("claim a subdomain first".into()));
            };
            if !fedlink_core::valid_account(name) {
                return Ok(Err(
                    "an account name is 1-30 characters of a-z, 0-9 and _".into()
                ));
            }
            let key = format!("{name}.{sub}");
            if db.source(&key).await?.is_some() {
                return Ok(Err(format!("{} exists already", ap::handle(domain, &key))));
            }
            let mut config = SourceConfig {
                name: key.clone(),
                display_name: display_name.clone(),
                summary: summary.clone(),
                enabled: true,
                ..Default::default()
            };
            // What it posts is tested before the account exists, and fixed.
            if sources.is_empty() {
                return Ok(Err("choose what the account posts".into()));
            }
            set_sources(&mut config, sources);
            let found = match checked(app, &config).await? {
                Ok(f) => f,
                Err(reason) => return Ok(Err(reason)),
            };
            let keys = tokio::task::spawn_blocking(generate_actor_keypair).await??;
            db.create_source(&config, &keys.private_key, &keys.public_key)
                .await?;
            // Portal-only columns: kept by an update.
            db.update_source(&config).await?;
            db.set_owner(&key, Some(persona)).await?;
            if let Some((kind, _)) = &found.contract {
                db.set_detected_kind(&key, kind).await?;
            }
            Ok(format!("{}: {}", ap::handle(domain, &key), found.summary()))
        }
        Request::UpdateProfile {
            handle,
            display_name,
            summary,
            enabled,
        } => {
            let s = match owned(app, persona, handle).await? {
                Ok(s) => s,
                Err(e) => return Ok(Err(e)),
            };
            if s.parent.is_some() {
                // Claimed: the profile is the persona's, the posts the contract's.
                db.set_profile(&s.config.name, display_name.as_deref(), summary.as_deref())
                    .await?;
            } else {
                let mut c = s.config.clone();
                c.display_name = display_name.clone();
                c.summary = summary.clone();
                c.enabled = *enabled;
                db.update_source(&c).await?;
            }
            Ok(handle.clone())
        }
        Request::DeleteAccount { handle } => {
            let s = match owned(app, persona, handle).await? {
                Ok(s) => s,
                Err(e) => return Ok(Err(e)),
            };
            if s.parent.is_some() {
                db.set_owner(&s.config.name, None).await?;
                Ok(format!("released {handle}"))
            } else {
                db.delete_source(&s.config.name).await?;
                Ok(format!("deleted {handle}"))
            }
        }
        // Claims are carried out by `claim` and `check_proofs`, devices by
        // `device_request`: never approved.
        Request::ClaimAuthor { .. } | Request::ClaimOwnAuthor => {
            Err("a claim needs its proof".into())
        }
        Request::NameDevice { .. }
        | Request::UnlinkDevice { .. }
        | Request::Appeal { .. }
        | Request::SetAliases { .. } => Err("handled where it comes in".into()),
    })
}

fn set_sources(c: &mut SourceConfig, spec: &SourceSpec) {
    c.site = spec.site.clone();
    c.feed_path = spec.feed_path.clone();
    c.owner_key = spec.owner_key.clone();
    c.contract = spec.contract.clone();
    c.portal_outbox = spec.portal;
    c.kind = None;
}

/// The admin's checks on the account's own name, then the same read test
/// the portal ran: every source must work.
async fn checked(app: &App, c: &SourceConfig) -> Result<Result<Tested, String>> {
    let check = SourceConfig {
        name: ap::account_host(&app.domain, &c.name).0,
        ..c.clone()
    };
    if let Some(p) = check.problem() {
        return Ok(Err(p));
    }
    test_sources(app, c).await
}

/// What a test of an account's sources found.
#[derive(Default)]
pub struct Tested {
    portal: bool,
    website: Option<fedlink_extract::Found>,
    outbox: Option<fedlink_extract::Found>,
    contract: Option<(String, fedlink_extract::Found)>,
}

impl Tested {
    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.portal {
            parts.push("posts written in the portal".to_string());
        }
        if let Some(f) = &self.website {
            parts.push(format!("feed with {} posts", f.posts));
        }
        if let Some(f) = &self.outbox {
            parts.push(format!("outbox with {} posts", f.posts));
        }
        if let Some((kind, f)) = &self.contract {
            parts.push(format!("{kind} with {} posts", f.posts));
        }
        if parts.is_empty() {
            "no sources".into()
        } else {
            parts.join(", ")
        }
    }
}

/// Reads every source of `c` from the network, as the bridge will: a
/// website's feed, an owner's outbox, a single-author contract. The reason
/// if one fails.
pub async fn test_sources(app: &App, c: &SourceConfig) -> Result<Result<Tested, String>> {
    use std::str::FromStr;
    let mut t = Tested {
        portal: c.portal_outbox,
        ..Default::default()
    };
    let instance =
        |id: &str| ContractInstanceId::from_str(id).map_err(|e| format!("contract id {id}: {e}"));
    if let (Some(site), Some(path)) = (&c.site, &c.feed_path) {
        let id = match instance(site) {
            Ok(id) => id,
            Err(e) => return Ok(Err(e)),
        };
        let Some(state) = app.node.get(id).await? else {
            return Ok(Err(format!("the website {site} is not on the network")));
        };
        match fedlink_extract::check_website(&state, path) {
            Ok(f) => t.website = Some(f),
            Err(e) => return Ok(Err(format!("the website's feed: {e:#}"))),
        }
    }
    if let Some(owner) = &c.owner_key {
        let state = match parse_key(owner) {
            Ok(k) => {
                app.node
                    .get(*contract_key(&k, fedlink_core::OUTBOX).id())
                    .await?
            }
            Err(_) => None,
        };
        match fedlink_extract::check_outbox(state.as_deref(), owner) {
            Ok(f) => t.outbox = Some(f),
            Err(e) => return Ok(Err(format!("the outbox: {e:#}"))),
        }
    }
    if let Some(contract) = &c.contract {
        let id = match instance(contract) {
            Ok(id) => id,
            Err(e) => return Ok(Err(e)),
        };
        let Some((state, params, code_hash)) = app.node.get_contract(id).await? else {
            return Ok(Err(format!(
                "the contract {contract} is not on the network"
            )));
        };
        match fedlink_extract::check_contract(contract, &code_hash, &state, &params) {
            Ok(found) => t.contract = Some(found),
            Err(e) => return Ok(Err(format!("{e:#}"))),
        }
    }
    Ok(Ok(t))
}

/// The account name of `@user@host`, if it is ours.
fn account(domain: &str, handle: &str) -> Option<String> {
    let (user, host) = handle.trim_start_matches('@').split_once('@')?;
    ap::account_name(domain, user, host)
}

/// `Request::SetAliases`: resolving the aliases needs the fediverse side.
async fn set_aliases(
    data: &Ctx,
    persona: &str,
    handle: &str,
    aliases: &[String],
) -> Result<Outcome> {
    let s = match owned(data, persona, handle).await? {
        Ok(s) => s,
        Err(reason) => return Ok(Outcome::Rejected { reason }),
    };
    let verdict = ap::set_aliases(data, &s.config.name, aliases).await?;
    data.db.touch_persona(persona).await?;
    Ok(match verdict {
        Ok(ids) if ids.is_empty() => Outcome::Done {
            detail: format!("{handle} has no aliases"),
        },
        Ok(ids) => Outcome::Done {
            detail: format!("{handle} also is {}", ids.join(", ")),
        },
        Err(reason) => Outcome::Rejected { reason },
    })
}

async fn owned(app: &App, persona: &str, handle: &str) -> Result<Result<db::Source, String>> {
    let Some(key) = account(&app.domain, handle) else {
        return Ok(Err(format!("{handle} is not an account of this bridge")));
    };
    Ok(match app.db.source(&key).await? {
        Some(s) if s.persona.as_deref() == Some(persona) => Ok(s),
        _ => Err(format!("{handle} is not yours")),
    })
}

/// One device's response entries as last written: id -> (JSON, sealed entry).
pub type Written = HashMap<String, (String, Entry<Sealed>)>;

/// The entries a device should see now: every request of its persona with
/// its outcome, and the persona's state, one entry per part.
async fn entries(app: &App, persona: &str) -> Result<Vec<(String, u64, serde_json::Value)>> {
    let now = Utc::now().timestamp() as u64;
    let mut out = Vec::new();
    for r in app.db.requests_of_persona(persona).await? {
        let Ok(request) = serde_json::from_str::<Request>(&r.request) else {
            continue; // unreadable when it came in
        };
        let answer = Answer {
            request,
            outcome: serde_json::from_str(&r.outcome)?,
        };
        out.push((r.id, r.at as u64, serde_json::to_value(answer)?));
    }
    let state = persona_state(app, persona).await?;
    out.push((
        SUBDOMAIN.into(),
        now,
        serde_json::to_value(&state.subdomain)?,
    ));
    out.push((DEVICES.into(), now, serde_json::to_value(&state.devices)?));
    out.push((BAN.into(), now, serde_json::to_value(&state.banned)?));
    for a in state.accounts {
        out.push((account_entry(&a.name), now, serde_json::to_value(&a)?));
    }
    Ok(out)
}

/// The log to write for `fresh`, reusing `written` entries whose JSON did not
/// change (same bytes, same time); `None` when nothing changed.
fn delta(
    written: &Written,
    fresh: Vec<(String, u64, serde_json::Value)>,
    mut seal: impl FnMut(&serde_json::Value) -> Sealed,
) -> Option<(Written, Log<Sealed>)> {
    let fresh: Vec<(String, u64, serde_json::Value, String)> = fresh
        .into_iter()
        .map(|(id, at, v)| {
            let json = v.to_string();
            (id, at, v, json)
        })
        .collect();
    let unchanged = fresh.len() == written.len()
        && fresh
            .iter()
            .all(|(id, _, _, json)| written.get(id).is_some_and(|(old, _)| old == json));
    if unchanged {
        return None;
    }
    let mut next = Written::new();
    let mut log = Log::default();
    for (id, at, value, json) in fresh {
        let entry = match written.get(&id) {
            Some((old, entry)) if *old == json => entry.clone(),
            _ => Entry {
                id: id.clone(),
                at,
                item: seal(&value),
            },
        };
        log.entries.push(entry.clone());
        next.insert(id, (json, entry));
    }
    Some((next, log))
}

/// Pushes what changed to every linked device: post and follower counts,
/// another device's requests, a new device. Each shard is rewritten only
/// when one of its entries changed. Unlinked devices get nothing.
///
/// ponytail: every device's entries are recomputed on each call; cache per
/// persona if there are many devices.
pub async fn refresh_responses(app: &App) -> Result<()> {
    let mut cache = app.responses.lock().await;
    for (app_key, persona, _) in app.db.app_keys().await? {
        let vk = parse_key(&app_key)?;
        let fresh = entries(app, &persona).await?;
        let written = cache.get(&app_key).cloned().unwrap_or_default();
        let key = &app.inbox_key;
        let Some((next, log)) = delta(&written, fresh, |v| {
            Sealed::seal(v, key, &vk, fedlink_core::node::random())
        }) else {
            continue;
        };
        let shard = responses_name(&vk);
        let version = Utc::now().timestamp_millis() as u64;
        let bytes = fedlink_core::write(&log, &app.inbox_key, &shard, version)?;
        app.portal_node
            .put(
                fedlink_core::CONTRACT_WASM,
                fedlink_core::params(&app.inbox_key.verifying_key(), &shard),
                bytes,
            )
            .await?;
        let changed = log
            .entries
            .iter()
            .filter(|e| written.get(&e.id).is_none_or(|(_, old)| old.item != e.item))
            .count();
        info!(
            app_key,
            entries = log.entries.len(),
            changed,
            "responses published"
        );
        cache.insert(app_key, next);
    }
    Ok(())
}

/// Bans a persona (`Some(reason)`, shown on its portal page) or lifts the
/// ban. A ban refuses its open and future requests and turns its accounts
/// off; lifting it turns them back on. `false`: no such persona.
pub async fn ban(app: &App, persona: &str, reason: Option<&str>) -> Result<bool> {
    if !app.db.set_banned(persona, reason).await? {
        return Ok(false);
    }
    for s in app.db.owned(persona).await? {
        let mut c = s.config;
        c.enabled = reason.is_none();
        app.db.update_source(&c).await?;
    }
    if let Some(reason) = reason {
        let rejected = Outcome::Rejected {
            reason: format!("you are banned from this bridge: {reason}"),
        };
        for r in app.db.requests_of_persona(persona).await? {
            let open = serde_json::from_str::<Outcome>(&r.outcome).is_ok_and(|o| !o.is_final());
            if open {
                app.db
                    .set_outcome(&r.app_key, &r.id, &serde_json::to_string(&rejected)?)
                    .await?;
            }
        }
    }
    app.db.touch_persona(persona).await?;
    app.sources_changed.notify_one();
    app.inbox_changed.notify_one();
    Ok(true)
}

async fn persona_state(app: &App, persona: &str) -> Result<PersonaState> {
    let me = app.db.persona(persona).await?;
    let mut accounts = Vec::new();
    for s in app.db.owned(persona).await? {
        let kind = s.kind().map(str::to_owned);
        let (followers, _, posts, _) = app.db.counts(&s.config.name).await?;
        accounts.push(OwnedAccount {
            handle: ap::handle(&app.domain, &s.config.name),
            name: s.config.name.clone(),
            portal: s.config.portal_outbox,
            display_name: s.config.display_name,
            summary: s.config.summary,
            site: s.config.site,
            feed_path: s.config.feed_path,
            owner_key: s.config.owner_key,
            kind,
            contract: s.config.contract,
            enabled: s.config.enabled,
            claimed: s.parent.is_some(),
            posts,
            followers,
            following: app
                .db
                .following(&s.config.name)
                .await?
                .into_iter()
                .map(|(actor, handle, accepted)| Following {
                    actor,
                    handle,
                    accepted,
                })
                .collect(),
            error: s.last_error.clone(),
            also_known_as: s.also_known_as.clone(),
        });
    }
    let devices = app
        .db
        .devices(persona)
        .await?
        .into_iter()
        .map(|(app_key, name)| Device { app_key, name })
        .collect();
    let (subdomain, banned) = me.map(|p| (p.subdomain, p.banned)).unwrap_or_default();
    Ok(PersonaState {
        subdomain,
        banned,
        accounts,
        devices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_are_reproducible() {
        let dir = std::env::temp_dir().join(format!("fedlink-portal-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<p>hi</p>").unwrap();
        std::fs::write(dir.join("assets").join("a.js"), "x").unwrap();
        let a = archive(&dir, b"{}").unwrap();
        assert_eq!(a, archive(&dir, b"{}").unwrap());
        assert_ne!(a, archive(&dir, b"{\"x\":1}").unwrap());
        std::fs::remove_dir_all(&dir).unwrap();

        let key = SigningKey::from_bytes(&[4; 32]);
        let state = web_state(&key, 1, &a).unwrap();
        assert_eq!(&state[state.len() - a.len()..], a.as_slice());
        let addresses = addresses(&key.verifying_key());
        assert!(addresses.app_path.starts_with("/v1/contract/web/"));
    }

    #[test]
    fn apps_compute_the_portal_address() {
        let key = SigningKey::from_bytes(&[4; 32]);
        assert_eq!(
            fedlink_core::portal::portal_app_path(&key.verifying_key()),
            addresses(&key.verifying_key()).app_path,
            "WEB_CONTAINER_CODE_HASH is web-container-contract.wasm's"
        );
    }

    #[test]
    fn apps_register_without_the_portal_page() {
        // What Radica does with its persona key: certify an app key of its
        // own for the portal's path, and register it.
        use ed25519_dalek::Signer;
        use fedlink_core::portal::{
            bare_credential, connect_challenge, connect_message, registration_delta,
        };
        let bridge = SigningKey::from_bytes(&[2; 32]);
        let persona = SigningKey::from_bytes(&[5; 32]);
        let app = SigningKey::from_bytes(&[6; 32]);
        let a = addresses(&bridge.verifying_key());
        let base = format!("http://127.0.0.1:7509{}", a.app_path);
        let challenge = connect_challenge(&app.verifying_key(), "n1");
        let pk = persona.verifying_key().to_bytes();
        let sig = persona.sign(&connect_message(&pk, &base, &challenge, 42));
        let credential = bare_credential(&pk, &base, &challenge, 42, &hex::encode(sig.to_bytes()));
        let r = Registration::new(credential, &app, &a.meta_params);
        let who = fedlink_meta_contract::check_registration(&r, &a.meta_params, POH_ISSUERS)
            .expect("the meta contract admits it");
        assert_eq!(
            (who.persona, who.app_key, who.proof),
            (persona.verifying_key(), app.verifying_key(), None)
        );
        let delta: fedlink_meta_contract::MetaDelta =
            serde_json::from_slice(&registration_delta(&r)).unwrap();
        assert_eq!(delta.registrations, std::slice::from_ref(&r));
        let config = SignedConfig::sign(
            Config {
                version: 1,
                domain: "b.example".into(),
                approvals: true,
            },
            &bridge,
            &a.meta_params,
        );
        let start = MetaState {
            config,
            registrations: vec![],
        };
        let merged =
            fedlink_meta_contract::merge(Some(start), delta, &a.meta_params, POH_ISSUERS).unwrap();
        assert_eq!(merged.registrations, [r]);
        // Bound to the portal: another app's path is refused.
        let other = "http://127.0.0.1:7509/v1/contract/web/Other/";
        let sig = persona.sign(&connect_message(&pk, other, &challenge, 42));
        let wrong = bare_credential(&pk, other, &challenge, 42, &hex::encode(sig.to_bytes()));
        let r = Registration::new(wrong, &app, &a.meta_params);
        assert!(
            fedlink_meta_contract::check_registration(&r, &a.meta_params, POH_ISSUERS).is_err()
        );
    }

    #[test]
    fn pointer_wasm_is_the_frozen_one() {
        let hash = bs58::encode(blake3::hash(POINTER_WASM).as_bytes()).into_string();
        assert_eq!(hash, freenet_migrate::pointer::POINTER_CODE_HASH_B58);
    }

    #[test]
    fn persona_keys_match_authors() {
        let persona =
            fedlink_core::key_to_string(&SigningKey::from_bytes(&[3; 32]).verifying_key());
        let hex_key = hex::encode(parse_key(&persona).unwrap().as_bytes());
        assert!(author_is_persona(&persona, &persona));
        assert!(author_is_persona(&hex_key, &persona), "Radica's hex");
        assert!(!author_is_persona("Ada", &persona));
        assert!(!author_is_persona(&hex_key, "not a key"));
    }

    #[test]
    fn deltas_keep_unchanged_entries() {
        let v = |n: i64| serde_json::json!({ "posts": n });
        let mut sealed = 0;
        let seal = |_: &serde_json::Value| {
            sealed += 1;
            Sealed {
                nonce: [sealed as u8; 24],
                data: vec![],
            }
        };
        let fresh = |a, b| {
            vec![
                ("account:a".to_string(), 1, v(a)),
                ("account:b".to_string(), 1, v(b)),
            ]
        };
        let (written, log) = delta(&Written::new(), fresh(1, 1), seal).unwrap();
        assert_eq!(log.entries.len(), 2);
        let mut sealed = 10;
        let seal = |_: &serde_json::Value| {
            sealed += 1;
            Sealed {
                nonce: [sealed as u8; 24],
                data: vec![],
            }
        };
        assert!(
            delta(&written, fresh(1, 1), seal).is_none(),
            "nothing changed"
        );
        let (_, log) = delta(&written, fresh(1, 2), |_| Sealed {
            nonce: [99; 24],
            data: vec![],
        })
        .unwrap();
        assert_eq!(
            log.entries[0].item, written["account:a"].1.item,
            "a is kept as it was"
        );
        assert_eq!(log.entries[1].item.nonce, [99; 24], "b is sealed anew");
        let (_, log) = delta(
            &written,
            vec![("account:a".to_string(), 1, v(1))],
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(log.entries.len(), 1, "a removed entry changes the shard");
    }

    #[test]
    fn approvals() {
        assert!(needs_approval(&Request::ClaimSubdomain {
            name: "a".into()
        }));
        assert!(!needs_approval(&Request::DeleteAccount {
            handle: "@a@b".into()
        }));
    }
}
