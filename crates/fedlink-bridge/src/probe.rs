//! `fedlink-bridge test`: reads sources from a node the way the bridge and
//! the portal do (`fedlink_extract`), and says whether they can be linked.

use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use fedlink_core::node::Node;
use freenet_stdlib::prelude::ContractInstanceId;

#[derive(clap::Args)]
pub struct Test {
    /// The node's WebSocket API.
    #[arg(long, default_value = fedlink_core::node::DEFAULT_URL)]
    node: String,
    /// Any contract: its kind, whether a user can link it, and for a
    /// website the feeds inside it.
    #[arg(long)]
    contract: Option<String>,
    /// A website, with `--feed`: the feed the bridge would read.
    #[arg(long, requires = "feed")]
    site: Option<String>,
    /// Path of the feed inside `--site`.
    #[arg(long, requires = "site")]
    feed: Option<String>,
    /// An owner public key: its outbox.
    #[arg(long)]
    owner: Option<String>,
}

fn id(s: &str) -> Result<ContractInstanceId> {
    ContractInstanceId::from_str(s).map_err(|e| anyhow!("contract id {s}: {e}"))
}

fn show(found: &fedlink_extract::Found) -> String {
    let mut out = format!("{} posts", found.posts);
    for n in &found.newest {
        out.push_str(&format!("\n      - {n}"));
    }
    out
}

/// Prints what each source holds; fails if one does not work.
pub async fn run(t: Test) -> Result<()> {
    if t.contract.is_none() && t.site.is_none() && t.owner.is_none() {
        anyhow::bail!("give --contract, --site with --feed, or --owner");
    }
    let node = Node::new(t.node, Duration::from_secs(120));
    let mut failed = false;

    if let Some(contract) = &t.contract {
        let (state, params, code_hash) = node
            .get_contract(id(contract)?)
            .await?
            .with_context(|| format!("{contract} is not on the network"))?;
        let kind = fedlink_extract::kind_of(contract, &code_hash, &state)?;
        println!("contract {contract}: {kind}");
        match fedlink_extract::check_contract(contract, &code_hash, &state, &params) {
            Ok((_, f)) => println!("  linkable to a user account: {}", show(&f)),
            Err(e) => {
                println!("  not linkable to a user account: {e:#}");
                if fedlink_extract::is_index(&kind) {
                    let posts =
                        fedlink_extract::posts(&kind, contract, &code_hash, &state, &params)?;
                    println!(
                        "  an admin can add it as an extracted contract ({} posts)",
                        posts.len()
                    );
                } else {
                    failed = true;
                }
            }
        }
        if kind == fedlink_extract::kinds::WEBSITE || kind == fedlink_extract::kinds::DELTA_SITE {
            match fedlink_extract::feeds_in_website(&state) {
                Ok(feeds) if feeds.is_empty() => println!("  no feed files in the website"),
                Ok(feeds) => {
                    println!("  feed files:");
                    for (path, found) in feeds {
                        match found {
                            Ok(f) => println!("    {path}: usable, {}", show(&f)),
                            Err(e) => println!("    {path}: not usable: {e:#}"),
                        }
                    }
                }
                Err(e) => println!("  cannot list the website: {e:#}"),
            }
        }
    }

    if let (Some(site), Some(feed)) = (&t.site, &t.feed) {
        let state = node
            .get(id(site)?)
            .await?
            .with_context(|| format!("{site} is not on the network"))?;
        match fedlink_extract::check_website(&state, feed) {
            Ok(f) => println!("feed {feed} in {site}: {}", show(&f)),
            Err(e) => {
                println!("feed {feed} in {site}: {e:#}");
                failed = true;
            }
        }
    }

    if let Some(owner) = &t.owner {
        let state = match fedlink_core::parse_key(owner) {
            Ok(k) => {
                node.get(*fedlink_core::contract_key(&k, fedlink_core::OUTBOX).id())
                    .await?
            }
            Err(_) => None,
        };
        match fedlink_extract::check_outbox(state.as_deref(), owner) {
            Ok(f) if state.is_none() => {
                println!("outbox of {owner}: empty so far ({} posts)", f.posts)
            }
            Ok(f) => println!("outbox of {owner}: {}", show(&f)),
            Err(e) => {
                println!("outbox of {owner}: {e:#}");
                failed = true;
            }
        }
    }

    if failed {
        anyhow::bail!("a source does not work");
    }
    Ok(())
}
