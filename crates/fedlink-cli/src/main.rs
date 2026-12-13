//! `fedlink`: the site owner's side of the outbox, and a reader for the inbox.
//! With `--account`, the same commands go to a portal device's outbox for an
//! account its persona owns; `fedlink portal` registers such a device and
//! talks to the bridge as the portal page does.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use fedlink_core::node::{DEFAULT_URL, Node, generate_key, load_key, save_key};
use fedlink_core::portal::{
    REQUESTS, Registration, Request, Sealed, bare_credential, connect_challenge, connect_message,
    meta_key, meta_pointer_id, portal_app_path, portal_outbox_name, read_responses,
    registration_delta, responses_name,
};
use fedlink_core::{
    Command, Inbound, Log, OUTBOX, contract_key, inbox_name, key_to_string, parse_key,
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// The node's WebSocket API.
    #[arg(long, env = "FEDLINK_NODE", default_value = DEFAULT_URL, global = true)]
    node: String,
    /// Seconds to wait for the node.
    #[arg(long, default_value_t = 120, global = true)]
    timeout: u64,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a signing key (owner or bridge) and print its public key.
    Keygen {
        path: PathBuf,
    },
    /// Print the contract id of an owner's outbox, or of a bridged account's inbox.
    Ids {
        /// Owner public key (base58).
        #[arg(long)]
        owner: Option<String>,
        /// Bridge public key (base58), with --account.
        #[arg(long, requires = "account")]
        bridge: Option<String>,
        #[arg(long)]
        account: Option<String>,
    },
    /// Follow a remote account (`user@host` or actor URL).
    Follow(Owner<Actor>),
    Unfollow(Owner<Actor>),
    /// Retract a post (fedlink post id or feed entry id).
    Delete(Owner<PostId>),
    /// Publish a post through the outbox.
    Post(Owner<NewPost>),
    /// Like a remote post (its ActivityPub id).
    Like(Owner<Object>),
    /// Take a like back.
    Unlike(Owner<Object>),
    /// Talk to a bridge's portal as a device of a persona.
    #[command(subcommand)]
    Portal(Portal),
    /// Print a bridged account's inbox as JSON lines.
    Inbox {
        /// Bridge public key (base58).
        #[arg(long, env = "FEDLINK_BRIDGE")]
        bridge: String,
        /// The account's name on the bridge.
        #[arg(long, env = "FEDLINK_ACCOUNT")]
        account: String,
    },
}

#[derive(clap::Args)]
struct Owner<T: clap::Args> {
    /// The owner's signing key file (with --account: the device's app key).
    #[arg(long, env = "FEDLINK_KEY")]
    key: PathBuf,
    /// Write to the device's outbox for this account (its stored name,
    /// e.g. `ada.radica` for `@ada@radica.<bridge>`) instead of the owner outbox.
    #[arg(long)]
    account: Option<String>,
    #[command(flatten)]
    args: T,
}

#[derive(clap::Args)]
struct Object {
    object: String,
}

#[derive(Subcommand)]
enum Portal {
    /// Register an app key for a persona with the bridge's meta contract,
    /// certified by the persona key itself (no badge, no Viso page).
    Register {
        #[command(flatten)]
        device: Device,
        /// The persona's signing key file.
        #[arg(long)]
        persona: PathBuf,
        /// Origin the certificate names, before the app's path.
        #[arg(long, default_value = "http://127.0.0.1:7509")]
        origin: String,
        /// A client app's path the bridge keeps a meta contract for
        /// (`client_apps`); the portal's by default.
        #[arg(long)]
        app_path: Option<String>,
    },
    /// Send a request (JSON, e.g. `{"op":"claim_author","handle":"@ada@radica.b"}`); prints its id.
    Request {
        #[command(flatten)]
        device: Device,
        request: String,
    },
    /// Print the bridge's answers and the persona's state, as JSON.
    Status {
        #[command(flatten)]
        device: Device,
    },
    /// Print the portal's app path.
    Path {
        /// Bridge public key (base58).
        #[arg(long, env = "FEDLINK_BRIDGE")]
        bridge: String,
    },
}

#[derive(clap::Args)]
struct Device {
    /// Bridge public key (base58).
    #[arg(long, env = "FEDLINK_BRIDGE")]
    bridge: String,
    /// The device's app key file.
    #[arg(long)]
    app: PathBuf,
}

fn key_file(path: &std::path::Path) -> Result<ed25519_dalek::SigningKey> {
    load_key(path).with_context(|| format!("reading {}", path.display()))
}

async fn portal(node: &Node, cmd: Portal) -> Result<()> {
    match cmd {
        Portal::Path { bridge } => {
            println!("{}", portal_app_path(&parse_key(&bridge)?));
        }
        Portal::Register {
            device,
            persona,
            origin,
            app_path,
        } => {
            let bridge = parse_key(&device.bridge)?;
            let app = key_file(&device.app)?;
            let persona = key_file(&persona)?;
            // The request log first, so the bridge can watch it at once.
            let requests = *contract_key(&app.verifying_key(), REQUESTS).id();
            if node.get(requests).await?.is_none() {
                node.append::<Sealed>(&app, REQUESTS, vec![]).await?;
            }
            let pointer = node
                .get(meta_pointer_id(&bridge))
                .await?
                .context("the bridge has not published its meta pointer yet")?;
            let path = app_path.unwrap_or_else(|| portal_app_path(&bridge));
            let key = meta_key(&bridge, &pointer, &path).map_err(anyhow::Error::msg)?;
            let base = format!("{}{path}", origin.trim_end_matches('/'));
            let challenge = connect_challenge(&app.verifying_key(), &fedlink_core::node::new_id());
            let ts = fedlink_core::node::now() * 1000;
            let pk = persona.verifying_key().to_bytes();
            let sig =
                ed25519_dalek::Signer::sign(&persona, &connect_message(&pk, &base, &challenge, ts));
            let credential = bare_credential(&pk, &base, &challenge, ts, &hex_of(&sig.to_bytes()));
            let params = fedlink_core::portal::meta_params(&bridge, &path);
            let registration = Registration::new(credential, &app, &params);
            node.update(key, registration_delta(&registration)).await?;
            println!("{}", key_to_string(&app.verifying_key()));
        }
        Portal::Request { device, request } => {
            let bridge = parse_key(&device.bridge)?;
            let app = key_file(&device.app)?;
            let request: Request =
                serde_json::from_str(&request).context("the request is not a portal request")?;
            let sealed = Sealed::seal(&request, &app, &bridge, fedlink_core::node::random());
            for e in node.append(&app, REQUESTS, vec![sealed]).await? {
                println!("{}", e.id);
            }
        }
        Portal::Status { device } => {
            let bridge = parse_key(&device.bridge)?;
            let app = key_file(&device.app)?;
            let (_, log): (u64, Log<Sealed>) = node
                .read_log(&bridge, &responses_name(&app.verifying_key()))
                .await?;
            let r = read_responses(&log, &app, &bridge);
            println!("{}", serde_json::to_string(&r)?);
        }
    }
    Ok(())
}

#[derive(clap::Args)]
struct Actor {
    actor: String,
}

#[derive(clap::Args)]
struct PostId {
    post: String,
}

#[derive(clap::Args)]
struct NewPost {
    /// HTML.
    content: String,
    /// ActivityPub id of the post this replies to.
    #[arg(long)]
    in_reply_to: Option<String>,
}

fn hex_of(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let node = Node::new(cli.node, Duration::from_secs(cli.timeout));
    let command = match cli.cmd {
        Cmd::Keygen { path } => {
            let key = generate_key();
            save_key(&path, &key).with_context(|| format!("writing {}", path.display()))?;
            println!("{}", key_to_string(&key.verifying_key()));
            return Ok(());
        }
        Cmd::Ids {
            owner,
            bridge,
            account,
        } => {
            if let Some(owner) = owner {
                println!(
                    "{OUTBOX}: {}",
                    contract_key(&parse_key(&owner)?, OUTBOX).id()
                );
            }
            if let (Some(bridge), Some(account)) = (bridge, account) {
                let name = inbox_name(&account);
                println!("{name}: {}", contract_key(&parse_key(&bridge)?, &name).id());
            }
            return Ok(());
        }
        Cmd::Inbox { bridge, account } => {
            let (_, log) = node
                .read_log::<Inbound>(&parse_key(&bridge)?, &inbox_name(&account))
                .await?;
            for entry in log.entries {
                println!("{}", serde_json::to_string(&entry)?);
            }
            return Ok(());
        }
        Cmd::Follow(o) => (
            o.key,
            o.account,
            Command::Follow {
                actor: o.args.actor,
            },
        ),
        Cmd::Unfollow(o) => (
            o.key,
            o.account,
            Command::Unfollow {
                actor: o.args.actor,
            },
        ),
        Cmd::Delete(o) => (o.key, o.account, Command::Delete { post: o.args.post }),
        Cmd::Post(o) => (
            o.key,
            o.account,
            Command::Post {
                content: o.args.content,
                in_reply_to: o.args.in_reply_to,
            },
        ),
        Cmd::Like(o) => (
            o.key,
            o.account,
            Command::Like {
                object: o.args.object,
            },
        ),
        Cmd::Unlike(o) => (
            o.key,
            o.account,
            Command::Unlike {
                object: o.args.object,
            },
        ),
        Cmd::Portal(p) => return portal(&node, p).await,
    };
    let (path, account, command) = command;
    let key = key_file(&path)?;
    let shard = match &account {
        Some(a) => portal_outbox_name(a),
        None => OUTBOX.to_owned(),
    };
    for entry in node.append(&key, &shard, vec![command]).await? {
        println!("{}", entry.id);
    }
    Ok(())
}
