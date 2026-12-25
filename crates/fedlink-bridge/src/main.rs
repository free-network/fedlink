//! fedlink-bridge: publishes Freenet sites to the fediverse and collects what
//! comes back into per-account inbox shards. See the README for the design.

mod admin;
mod ap;
mod db;
mod extract;
mod home;
mod media;
mod media_copy;
mod moderation;
mod portal;
mod probe;
mod sync;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use activitypub_federation::config::{FederationConfig, FederationMiddleware};
use anyhow::{Context, Result, bail};
use clap::Parser;
use ed25519_dalek::SigningKey;
use fedlink_core::node::{DEFAULT_URL, Node};
use serde::Deserialize;
use tokio::sync::Notify;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Configuration file.
    #[arg(long, short, env = "FEDLINK_CONFIG", default_value = "fedlink.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Test sources against a node, as the portal does before linking them.
    Test(probe::Test),
    /// Ask the configured moderation model about some text (`[moderation]`).
    Moderate {
        /// Texts to judge, each as one field.
        #[arg(required = true)]
        text: Vec<String>,
    },
}

/// The infrastructure; sources are managed in the admin UI.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// Public domain of the bridge; accounts are `@name@domain`. Serve it over HTTPS.
    domain: String,
    /// Where the fediverse-facing HTTP server listens (put a TLS proxy in front).
    #[serde(default = "default_bind")]
    bind: SocketAddr,
    /// Admin API and UI. Must be a loopback address: it is unauthenticated.
    #[serde(default = "default_admin_bind")]
    admin_bind: SocketAddr,
    /// Directory with the built admin UI (crates/fedlink-admin).
    admin_ui: Option<PathBuf>,
    /// `sqlite://path?mode=rwc` or `postgres://…`.
    #[serde(default = "default_database")]
    database: String,
    /// The Freenet node's WebSocket API.
    #[serde(default = "default_node")]
    node: String,
    /// Seconds between syncs.
    #[serde(default = "default_poll")]
    poll_secs: u64,
    /// The portal page (output of `nix build .#fedlink-portal`): published on
    /// Freenet with the meta contract, so badge holders can ask for accounts.
    portal: Option<PathBuf>,
    /// Automatic moderation of portal requests (`OPENAI_API_KEY` from the
    /// environment): needed for the admin's "LLM" approval mode.
    moderation: Option<moderation::Config>,
    /// Local testing only: our own URLs are `http://`, peers may be plain
    /// HTTP and on loopback, and `domain` may carry a port (`localhost:8180`).
    #[serde(default)]
    debug: bool,
    /// Apps besides the portal page whose personas register with the
    /// bridge, by app path (`/v1/contract/web/<id>/`, e.g. Radica's): the
    /// bridge keeps a meta contract for each, admitting sign-in
    /// certificates for that app. Each a path, or `{ name, path }`.
    #[serde(default)]
    client_apps: Vec<ClientApp>,
}

/// An entry of `client_apps`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(from = "ClientAppEntry")]
pub struct ClientApp {
    /// What pages call the app.
    pub name: Option<String>,
    /// `/v1/contract/web/<id>/`
    pub path: String,
}

#[derive(Deserialize)]
#[serde(
    untagged,
    deny_unknown_fields,
    expecting = "expected an app path or { name = \"…\", path = \"…\" }"
)]
enum ClientAppEntry {
    Path(String),
    Named { name: String, path: String },
}

impl From<ClientAppEntry> for ClientApp {
    fn from(entry: ClientAppEntry) -> Self {
        match entry {
            ClientAppEntry::Path(path) => Self { name: None, path },
            ClientAppEntry::Named { name, path } => Self {
                name: Some(name),
                path,
            },
        }
    }
}

fn default_bind() -> SocketAddr {
    "127.0.0.1:8080".parse().unwrap()
}
fn default_admin_bind() -> SocketAddr {
    "127.0.0.1:8081".parse().unwrap()
}
fn default_database() -> String {
    "sqlite://fedlink.sqlite?mode=rwc".into()
}
fn default_node() -> String {
    DEFAULT_URL.into()
}
fn default_poll() -> u64 {
    300
}

/// Shared by every request handler and the background tasks.
pub struct App {
    pub db: db::Db,
    pub node: Node,
    /// The portal's own connection: its requests never queue behind a slow
    /// source read on `node`.
    pub portal_node: Node,
    pub domain: String,
    /// Signs every account's inbox shard.
    pub inbox_key: SigningKey,
    /// Wakes the sync loop early.
    pub sync_now: Notify,
    /// Makes the watcher resubscribe.
    pub sources_changed: Notify,
    /// Wakes the portal loop (`portal::portal_loop`).
    pub portal_now: Notify,
    /// Wakes the inbox publisher (and the portal's responses).
    pub inbox_changed: Notify,
    /// The bridge's own actor (`ap::instance_url`), which signs its fetches.
    pub instance: ap::DbActor,
    /// Client apps with a meta contract of their own (`portal::metas`).
    pub client_apps: Vec<ClientApp>,
    /// The portal's built files, if the bridge publishes a portal.
    pub portal: Option<PathBuf>,
    /// Automatic moderation, when `[moderation]` is configured.
    pub moderator: Option<moderation::Moderator>,
    /// What each device's response shard last held (`portal::refresh_responses`).
    pub responses: tokio::sync::Mutex<std::collections::HashMap<String, portal::Written>>,
    /// Radica feeds the network did not deliver, and when to try them again
    /// (`extract::radica_docs`).
    pub feed_misses: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// Radica feeds' states as last read, and when (`extract::radica_docs`).
    pub feed_cache:
        std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Vec<u8>)>>,
    /// Contracts the node reported changed since the last sync; `*`: sync
    /// every source.
    pub changed: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl App {
    /// Wakes the sync loop to sync every source.
    pub fn sync_all(&self) {
        self.changed
            .lock()
            .expect("not poisoned")
            .insert("*".into());
        self.sync_now.notify_one();
        self.portal_now.notify_one();
    }

    /// Wakes the sync loop for the sources that read contract `id`.
    pub fn contract_changed(&self, id: &str) {
        self.feed_cache.lock().expect("not poisoned").remove(id);
        self.changed.lock().expect("not poisoned").insert(id.into());
        self.sync_now.notify_one();
        self.portal_now.notify_one();
    }
}

pub type Ctx = activitypub_federation::config::Data<Arc<App>>;

/// The client for fetches and deliveries: activitypub_federation's settings
/// (no redirects, 10 s timeouts) plus a User-Agent, which GoToSocial requires.
fn http_client(domain: &str) -> reqwest_middleware::ClientWithMiddleware {
    let timeout = Duration::from_secs(10);
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .connect_timeout(timeout)
        .user_agent(format!(
            "fedlink/{} (+{}://{domain}/)",
            env!("CARGO_PKG_VERSION"),
            ap::scheme()
        ))
        .build()
        .unwrap_or_default()
        .into()
}

/// The instance actor, its keypair made on first start and kept in the settings.
async fn instance_actor(db: &db::Db, domain: &str) -> Result<ap::DbActor> {
    let keys = match (
        db.setting("instance_private_key").await?,
        db.setting("instance_public_key").await?,
    ) {
        (Some(private), Some(public)) => (private, public),
        _ => {
            let k = tokio::task::spawn_blocking(
                activitypub_federation::http_signatures::generate_actor_keypair,
            )
            .await??;
            db.set_setting("instance_private_key", &k.private_key)
                .await?;
            db.set_setting("instance_public_key", &k.public_key).await?;
            (k.private_key, k.public_key)
        }
    };
    Ok(ap::instance_actor(domain, &keys.0, &keys.1))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,activitypub_federation=info".into()),
        )
        .init();
    let cli = Cli::parse();
    if let Some(Command::Test(t)) = cli.command {
        return probe::run(t).await;
    }
    let text = std::fs::read_to_string(&cli.config)
        .with_context(|| format!("reading {}", cli.config.display()))?;
    let config: Config =
        toml::from_str(&text).with_context(|| format!("parsing {}", cli.config.display()))?;
    if let Some(Command::Moderate { text }) = &cli.command {
        let m = config
            .moderation
            .as_ref()
            .context("no [moderation] in the configuration")?;
        let moderator = moderation::Moderator::new(m)?;
        let fields: Vec<(&str, &str)> = text.iter().map(|t| ("text", t.as_str())).collect();
        match moderator.check(&fields).await {
            Some(v) => println!("ok: {}\nreason: {}", v.ok, v.reason),
            None => bail!("no verdict after three tries"),
        }
        return Ok(());
    }
    for ClientApp { name, path } in &config.client_apps {
        if !portal::valid_app_path(path) {
            bail!("client_apps: {path} is not an app path (/v1/contract/web/<id>/)");
        }
        if name.as_ref().is_some_and(|n| n.trim().is_empty()) {
            bail!("client_apps: {path} has an empty name");
        }
    }
    if !config.admin_bind.ip().is_loopback() {
        bail!("admin_bind must be a loopback address: the admin API has no authentication");
    }

    ap::set_plain_http(config.debug);
    let db = db::Db::connect(&config.database).await?;
    let inbox_key = db.inbox_key().await?;
    let instance = instance_actor(&db, &config.domain).await?;
    let app = Arc::new(App {
        instance: instance.clone(),
        client_apps: config.client_apps.clone(),
        db,
        node: Node::new(config.node.clone(), Duration::from_secs(120)),
        portal_node: Node::new(config.node.clone(), Duration::from_secs(120)),
        portal_now: Notify::new(),
        domain: config.domain.clone(),
        inbox_key,
        sync_now: Notify::new(),
        sources_changed: Notify::new(),
        inbox_changed: Notify::new(),
        portal: config.portal.clone(),
        responses: Default::default(),
        feed_misses: Default::default(),
        feed_cache: Default::default(),
        changed: Default::default(),
        moderator: match &config.moderation {
            Some(m) => Some(moderation::Moderator::new(m).context("[moderation]")?),
            None => None,
        },
    });

    let federation = FederationConfig::builder()
        .domain(config.domain.clone())
        .app_data(app.clone())
        .debug(config.debug)
        .client(http_client(&config.domain))
        .signed_fetch_actor(&instance)
        // Signs Host and Date: Mastodon in secure mode refuses a signed GET without Host.
        .http_signature_compat(true)
        .build()
        .await?;

    let poll = Duration::from_secs(config.poll_secs);
    tokio::spawn(sync::run(federation.clone(), poll));
    tokio::spawn(sync::watch(app.clone(), poll));
    tokio::spawn(sync::publish_inboxes(app.clone()));
    if let Some(dir) = &app.portal {
        tokio::spawn(portal::portal_loop(federation.clone(), dir.clone()));
        tokio::spawn(portal::proof_loop(app.clone()));
    }

    let public = ap::router().layer(FederationMiddleware::new(federation.clone()));
    let admin = admin::router(federation.clone(), config.admin_ui.clone());

    let public_listener = tokio::net::TcpListener::bind(config.bind).await?;
    let admin_listener = tokio::net::TcpListener::bind(config.admin_bind).await?;
    tracing::info!(
        "fediverse side on {}, admin on http://{}, inbox key {}",
        config.bind,
        config.admin_bind,
        fedlink_core::key_to_string(&app.inbox_key.verifying_key())
    );
    tokio::try_join!(
        async {
            axum::serve(public_listener, public)
                .await
                .context("public server")
        },
        async {
            axum::serve(admin_listener, admin)
                .await
                .context("admin server")
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_apps_are_paths_or_named() {
        let config: Config = toml::from_str(
            r#"
            domain = "b.example"
            client_apps = ["/v1/contract/web/S/", { name = "Radica", path = "/v1/contract/web/R/" }]
            "#,
        )
        .unwrap();
        let app = |name: Option<&str>, path: &str| ClientApp {
            name: name.map(Into::into),
            path: path.into(),
        };
        assert_eq!(
            config.client_apps,
            [
                app(None, "/v1/contract/web/S/"),
                app(Some("Radica"), "/v1/contract/web/R/"),
            ]
        );
        let typo = r#"client_apps = [{ name = "R", path = "/", nam = "x" }]"#;
        assert!(
            toml::from_str::<Config>(&format!("domain = \"b\"\n{typo}"))
                .is_err_and(|e| e.to_string().contains("expected an app path or"))
        );
    }
}
