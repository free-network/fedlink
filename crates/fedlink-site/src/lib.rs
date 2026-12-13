//! fedlink for a Freenet site, in the browser.
//!
//! * Level 1: [`Site::inbox`] reads what the fediverse sent back (replies,
//!   likes, boosts, follows), verified against the bridge's key.
//! * Level 2: [`Site::publish`] appends to the owner's outbox, signed by
//!   `fedlink-delegate` on the owner's node.
//!
//! With the `widget` feature (default), loading the module also mounts the
//! drop-in widgets: `<div class="fedlink" data-bridge=… data-account=…
//! [data-post=…]>` shows replies, `<div class="fedlink-compose">` a post form.
//!
//! With the `js` feature (default), the module also exports `FedlinkSite`, the
//! same API for JavaScript/TypeScript (published to npm as `freenet-fedlink-site`).

use fedlink_core::{Entry, Inbound, Log};

/// What the widget shows for one post (or for the whole account without a post).
#[derive(Debug, Default, PartialEq)]
pub struct Reactions<'a> {
    pub notes: Vec<&'a Entry<Inbound>>,
    pub likes: usize,
    pub boosts: usize,
}

/// Replies to `post` (or every note, without one), oldest first, and counts.
pub fn reactions<'a>(log: &'a Log<Inbound>, post: Option<&str>) -> Reactions<'a> {
    let mut r = Reactions::default();
    for e in &log.entries {
        match &e.item {
            Inbound::Note { reply_to, .. } if post.is_none() || reply_to.as_deref() == post => {
                r.notes.push(e)
            }
            Inbound::Like { post: p, .. } if post.is_none_or(|x| x == p) => r.likes += 1,
            Inbound::Boost { post: p, .. } if post.is_none_or(|x| x == p) => r.boosts += 1,
            _ => {}
        }
    }
    r
}

#[cfg(target_arch = "wasm32")]
mod node;
#[cfg(target_arch = "wasm32")]
mod site;
#[cfg(target_arch = "wasm32")]
pub use site::Site;
#[cfg(all(target_arch = "wasm32", feature = "js"))]
mod js;
#[cfg(all(target_arch = "wasm32", feature = "widget"))]
mod widget;

#[cfg(test)]
mod tests {
    use super::*;
    use fedlink_core::Actor;

    fn entry(item: Inbound) -> Entry<Inbound> {
        Entry {
            id: "x".into(),
            at: 0,
            item,
        }
    }

    #[test]
    fn reactions_per_post() {
        let actor = Actor {
            id: "https://r/a".into(),
            handle: "@a@r".into(),
            ..Default::default()
        };
        let note = |reply_to: Option<&str>| Inbound::Note {
            object: "https://r/n".into(),
            actor: actor.clone(),
            content: "hi".into(),
            reply_to: reply_to.map(str::to_owned),
            url: None,
            in_reply_to: None,
            sensitive: false,
            summary: None,
            attachments: Vec::new(),
            published: None,
        };
        let log = Log {
            entries: vec![
                entry(note(Some("p1"))),
                entry(note(None)),
                entry(Inbound::Like {
                    actor: actor.clone(),
                    post: "p1".into(),
                }),
                entry(Inbound::Boost {
                    actor: actor.clone(),
                    post: "p2".into(),
                }),
                entry(Inbound::Followed { actor }),
            ],
        };
        let p1 = reactions(&log, Some("p1"));
        assert_eq!((p1.notes.len(), p1.likes, p1.boosts), (1, 1, 0));
        let all = reactions(&log, None);
        assert_eq!((all.notes.len(), all.likes, all.boosts), (2, 1, 1));
    }
}
