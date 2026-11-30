//! `fedlink`: the site owner's side of the outbox, and a reader for the inbox.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use fedlink_core::node::{DEFAULT_URL, Node, generate_key, load_key, save_key};
use fedlink_core::{Command, Inbound, OUTBOX, contract_key, inbox_name, key_to_string, parse_key};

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
    /// The owner's signing key file.
    #[arg(long, env = "FEDLINK_KEY")]
    key: PathBuf,
    #[command(flatten)]
    args: T,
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
            Command::Follow {
                actor: o.args.actor,
            },
        ),
        Cmd::Unfollow(o) => (
            o.key,
            Command::Unfollow {
                actor: o.args.actor,
            },
        ),
        Cmd::Delete(o) => (o.key, Command::Delete { post: o.args.post }),
        Cmd::Post(o) => (
            o.key,
            Command::Post {
                content: o.args.content,
                in_reply_to: o.args.in_reply_to,
            },
        ),
    };
    let (path, command) = command;
    let key = load_key(&path).with_context(|| format!("reading {}", path.display()))?;
    for entry in node.append(&key, OUTBOX, vec![command]).await? {
        println!("{}", entry.id);
    }
    Ok(())
}
