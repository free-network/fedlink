//! Admin API (see `fedlink_core::admin`) and the admin UI's static files.
//!
//! Unauthenticated, so it listens on loopback only (checked at startup), and
//! answers only requests addressed to a loopback host: a web page cannot reach
//! it through DNS rebinding.

use std::path::PathBuf;
use std::sync::Arc;

use activitypub_federation::config::FederationConfig;
use activitypub_federation::http_signatures::generate_actor_keypair;
use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use fedlink_core::admin::{
    AccountStatus, Aliases, ApprovalMode, Ban, Decision, PendingRequest, PersonaStatus,
    PortalSettings, PortalStatus, SourceConfig, SourceStatus, Status,
};
use fedlink_core::{contract_key, inbox_name, key_to_string};
use tower_http::services::{ServeDir, ServeFile};

use crate::{App, ap, extract, portal};

type AppState = State<Arc<App>>;

pub fn router(federation: FederationConfig<Arc<App>>, ui: Option<PathBuf>) -> Router {
    let app = federation.to_request_data().app_data().clone();
    let api = Router::new()
        .route("/api/status", get(status))
        .route("/api/sources", post(create))
        .route("/api/sources/:name", put(update).delete(remove))
        .route("/api/sync", post(sync))
        .route("/api/portal/settings", put(portal_settings))
        .route("/api/portal/requests/:app_key/:id", post(decide))
        .route("/api/portal/personas/:persona/ban", post(ban).delete(unban))
        .route("/api/accounts/:name/disable", post(disable).delete(enable))
        .route("/api/accounts/:name/aliases", put(aliases))
        .layer(axum::Extension(federation))
        .with_state(app);
    let api = match ui {
        Some(dir) => api
            .fallback_service(ServeDir::new(&dir).fallback(ServeFile::new(dir.join("index.html")))),
        None => api,
    };
    api.layer(middleware::from_fn(loopback_host_only))
}

async fn loopback_host_only(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let hostname = match host.rsplit_once(':') {
        Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    };
    if matches!(hostname, "localhost" | "127.0.0.1" | "[::1]") {
        next.run(req).await
    } else {
        (
            StatusCode::FORBIDDEN,
            "the admin interface answers only to localhost",
        )
            .into_response()
    }
}

struct ApiError(StatusCode, String);

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        let e = e.into();
        tracing::warn!("admin request failed: {e:#}");
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

async fn status(State(app): AppState) -> Result<Json<Status>, ApiError> {
    let bridge = app.inbox_key.verifying_key();
    let mut sources = Vec::new();
    for s in app.db.sources().await? {
        if s.parent.is_some() {
            continue;
        }
        // An extracted contract shows as its group account, with its accounts below.
        let mut accounts = Vec::new();
        let mut account = s.config.name.clone();
        if s.is_index() {
            account = format!("{0}.{0}", s.config.name);
            for a in app.db.accounts(&s.config.name).await? {
                let (followers, _, posts, _) = app.db.counts(&a.config.name).await?;
                let status = AccountStatus {
                    handle: ap::handle(&app.domain, &a.config.name),
                    display_name: a.config.display_name,
                    author: a.author,
                    followers,
                    posts,
                    inbox_id: contract_key(&bridge, &inbox_name(&a.config.name))
                        .id()
                        .to_string(),
                    disabled: a.disabled,
                    also_known_as: a.also_known_as,
                    name: a.config.name,
                };
                if status.author.is_none() {
                    accounts.insert(0, status);
                } else {
                    accounts.push(status);
                }
            }
        }
        let (followers, following, posts, inbox) = app.db.counts(&account).await?;
        // An index's group account shows its own among `accounts`.
        let also_known_as = if s.is_index() {
            Vec::new()
        } else {
            s.also_known_as.clone()
        };
        sources.push(SourceStatus {
            also_known_as,
            handle: ap::handle(&app.domain, &account),
            inbox_id: contract_key(&bridge, &inbox_name(&account))
                .id()
                .to_string(),
            kind: s.config.kind.clone().or(s.detected_kind),
            accounts,
            last_sync: s.last_sync,
            last_error: s.last_error,
            followers,
            following,
            posts,
            inbox,
            config: s.config,
        });
    }
    Ok(Json(Status {
        domain: app.domain.clone(),
        bridge_key: key_to_string(&bridge),
        sources,
        kinds: extract::kinds(),
        index_kinds: extract::kinds()
            .into_iter()
            .filter(|k| extract::is_index(k))
            .collect(),
        portal: match &app.portal {
            Some(_) => Some(portal_status(&app).await?),
            None => None,
        },
    }))
}

async fn portal_status(app: &App) -> anyhow::Result<PortalStatus> {
    let a = portal::addresses(&app.inbox_key.verifying_key());
    let mut personas = Vec::new();
    let mut subdomains = std::collections::HashMap::new();
    for p in app.db.personas().await? {
        let accounts = app
            .db
            .owned(&p.persona)
            .await?
            .iter()
            .map(|s| ap::handle(&app.domain, &s.config.name))
            .collect();
        subdomains.insert(p.persona.clone(), p.subdomain.clone());
        personas.push(PersonaStatus {
            persona: p.persona,
            subdomain: p.subdomain,
            proof: p.proof,
            accounts,
            banned: p.banned,
        });
    }
    let listed = |rows: Vec<crate::db::PortalRequest>| {
        rows.into_iter()
            .filter_map(|r| {
                // A request of an older protocol version: nothing to decide on.
                let request = serde_json::from_str(&r.request).ok()?;
                let (moderation, appeal, by_system) =
                    match serde_json::from_str::<fedlink_core::portal::Outcome>(&r.outcome) {
                        Ok(fedlink_core::portal::Outcome::Appealed {
                            reason,
                            appeal,
                            by_system,
                        }) => (
                            Some(reason),
                            Some(appeal).filter(|a| !a.is_empty()),
                            by_system,
                        ),
                        _ => (None, None, false),
                    };
                Some(PendingRequest {
                    subdomain: subdomains.get(&r.persona).cloned().flatten(),
                    request,
                    app_key: r.app_key,
                    id: r.id,
                    persona: r.persona,
                    at: r.at,
                    moderation,
                    appeal,
                    by_system,
                })
            })
            .collect::<Vec<_>>()
    };
    let pending = listed(app.db.pending_requests().await?);
    let appeals = listed(app.db.appealed_requests().await?);
    Ok(PortalStatus {
        url: format!("http://127.0.0.1:7509{}", a.app_path),
        meta: a.meta.to_string(),
        settings: PortalSettings {
            mode: portal::approval_mode(&app.db).await?,
        },
        moderation_available: app.moderator.is_some(),
        personas,
        pending,
        appeals,
    })
}

async fn portal_settings(
    State(app): AppState,
    Json(s): Json<PortalSettings>,
) -> Result<StatusCode, ApiError> {
    if app.portal.is_none() {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "no portal configured".into(),
        ));
    }
    if s.mode == ApprovalMode::Llm && app.moderator.is_none() {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "LLM moderation needs [moderation] in fedlink.toml and OPENAI_API_KEY".into(),
        ));
    }
    portal::set_approval_mode(&app.db, s.mode).await?;
    // The portal shows whether requests wait: a new config for the meta contract.
    let version: i64 = app
        .db
        .setting("config_version")
        .await?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    app.db
        .set_setting("config_version", &(version + 1).to_string())
        .await?;
    app.sync_all();
    Ok(StatusCode::NO_CONTENT)
}

async fn decide(
    State(app): AppState,
    Path((app_key, id)): Path<(String, String)>,
    Json(d): Json<Decision>,
) -> Result<StatusCode, ApiError> {
    if portal::decide(&app, &app_key, &id, d.approve, d.reason).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(StatusCode::NOT_FOUND, format!("no request {id}")))
    }
}

async fn ban(
    State(app): AppState,
    Path(persona): Path<String>,
    Json(b): Json<Ban>,
) -> Result<StatusCode, ApiError> {
    let reason = b.reason.trim();
    if reason.is_empty() || reason.chars().count() > 500 {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a ban needs a reason (1-500 characters): the persona sees it".into(),
        ));
    }
    banned(portal::ban(&app, &persona, Some(reason)).await?, &persona)
}

/// Turns an account of a multi-user source off (spam): the next sync
/// withdraws its posts and posts nothing new from it.
async fn disable(State(app): AppState, Path(name): Path<String>) -> Result<StatusCode, ApiError> {
    set_disabled(&app, &name, true).await
}

async fn enable(State(app): AppState, Path(name): Path<String>) -> Result<StatusCode, ApiError> {
    set_disabled(&app, &name, false).await
}

async fn set_disabled(app: &App, name: &str, disabled: bool) -> Result<StatusCode, ApiError> {
    if !app.db.set_disabled(name, disabled).await? {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no account {name} of a multi-user source"),
        ));
    }
    app.sync_all();
    Ok(StatusCode::NO_CONTENT)
}

/// Sets what an account also is (see [`Aliases`]): its actor ids.
async fn aliases(
    axum::Extension(federation): axum::Extension<FederationConfig<Arc<App>>>,
    Path(name): Path<String>,
    Json(body): Json<Aliases>,
) -> Result<Json<Vec<String>>, ApiError> {
    let data = federation.to_request_data();
    if !data.db.source(&name).await?.is_some_and(|s| s.is_account()) {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no account {name}"),
        ));
    }
    match ap::set_aliases(&data, &name, &body.aliases).await? {
        Ok(ids) => Ok(Json(ids)),
        Err(reason) => Err(ApiError(StatusCode::BAD_REQUEST, reason)),
    }
}

async fn unban(State(app): AppState, Path(persona): Path<String>) -> Result<StatusCode, ApiError> {
    banned(portal::ban(&app, &persona, None).await?, &persona)
}

fn banned(found: bool, persona: &str) -> Result<StatusCode, ApiError> {
    if found {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no persona {persona}"),
        ))
    }
}

fn check(config: &SourceConfig) -> Result<(), ApiError> {
    match config.problem() {
        Some(p) => Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, p)),
        None => Ok(()),
    }
}

/// A contract the admin bridges gets the subdomain `name`: it must be free
/// (no persona's) and the contract a multi-user one.
async fn multi_user(app: &App, config: &SourceConfig) -> Result<(), ApiError> {
    if fedlink_core::reserved_subdomain(&config.name) {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("{} is kept for the bridge itself", config.name),
        ));
    }
    if app.db.persona_of_subdomain(&config.name).await?.is_some() {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("{} is a portal user's subdomain", config.name),
        ));
    }
    let contract = config.contract.as_deref().unwrap_or_default();
    match extract::check_multi_user(app, contract, config.kind.as_deref()).await? {
        Ok(_) => Ok(()),
        Err(e) => Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, e)),
    }
}

/// A website feed or owner outbox must read before it is saved (a
/// multi-user contract is read by its first sync).
async fn test(app: &App, config: &SourceConfig) -> Result<(), ApiError> {
    if config.contract.is_some() || !config.enabled {
        return Ok(());
    }
    match portal::test_sources(app, config).await? {
        Ok(_) => Ok(()),
        Err(reason) => Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("testing the sources: {reason}"),
        )),
    }
}

async fn create(
    State(app): AppState,
    Json(config): Json<SourceConfig>,
) -> Result<StatusCode, ApiError> {
    check(&config)?;
    test(&app, &config).await?;
    if config.contract.is_some() {
        multi_user(&app, &config).await?;
    }
    if app.db.source(&config.name).await?.is_some() {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("{} exists already", config.name),
        ));
    }
    let keys = tokio::task::spawn_blocking(generate_actor_keypair).await??;
    app.db
        .create_source(&config, &keys.private_key, &keys.public_key)
        .await?;
    app.sources_changed.notify_one();
    app.sync_all();
    Ok(StatusCode::CREATED)
}

async fn update(
    State(app): AppState,
    Path(name): Path<String>,
    Json(config): Json<SourceConfig>,
) -> Result<StatusCode, ApiError> {
    if config.name != name {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "an account cannot be renamed".into(),
        ));
    }
    check(&config)?;
    test(&app, &config).await?;
    if !app.db.update_source(&config).await? {
        return Err(ApiError(StatusCode::NOT_FOUND, format!("no source {name}")));
    }
    app.sources_changed.notify_one();
    app.sync_all();
    Ok(StatusCode::NO_CONTENT)
}

/// ponytail: followers are not told (no Delete of the actor); they see it vanish.
async fn remove(State(app): AppState, Path(name): Path<String>) -> Result<StatusCode, ApiError> {
    if app.db.delete_source(&name).await? {
        app.sources_changed.notify_one();
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(StatusCode::NOT_FOUND, format!("no source {name}")))
    }
}

async fn sync(State(app): AppState) -> StatusCode {
    // Asked for by hand: Radica feeds are read again too.
    app.feed_cache.lock().expect("not poisoned").clear();
    app.sync_all();
    StatusCode::ACCEPTED
}
