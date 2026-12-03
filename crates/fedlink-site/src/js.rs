//! The JavaScript/TypeScript API: `new FedlinkSite()`, mirroring [`Site`].
//!
//! ```js
//! import init, { FedlinkSite } from "freenet-fedlink-site";
//! await init();
//! const site = new FedlinkSite();
//! const entries = await site.inbox(BRIDGE_KEY, "blog");
//! ```

use fedlink_core::Command;
use wasm_bindgen::prelude::*;

use crate::{Site, reactions};

// ponytail: hand-written; these JSON shapes are fixed by signed logs already on
// the network. Derive them with tsify if the core types grow.
#[wasm_bindgen(typescript_custom_section)]
const TYPES: &str = r#"
/** A remote account. */
export interface Actor { id: string; handle: string; name?: string }
/** What the bridge writes to an account's inbox. */
export type Inbound =
  | { type: "note"; object: string; actor: Actor; content: string; reply_to?: string; url?: string }
  | { type: "like"; actor: Actor; post: string }
  | { type: "boost"; actor: Actor; post: string }
  | { type: "followed"; actor: Actor };
/** An inbox entry; `at` is unix seconds. Note `content` is HTML sanitized by the bridge. */
export type InboxEntry = { id: string; at: number } & Inbound;
/** What the owner appends to the outbox. */
export type OutboxCommand =
  | { type: "post"; content: string; in_reply_to?: string }
  | { type: "follow"; actor: string }
  | { type: "unfollow"; actor: string }
  | { type: "delete"; post: string };
export interface Reactions { notes: InboxEntry[]; likes: number; boosts: number }
"#;

/// A page's connection to its Freenet node (and to the owner-key delegate).
#[wasm_bindgen(js_name = FedlinkSite)]
pub struct JsSite(Site);

fn parse(json: String) -> JsValue {
    js_sys::JSON::parse(&json).expect("serde_json writes valid JSON")
}

#[wasm_bindgen(js_class = FedlinkSite)]
impl JsSite {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self(Site::new())
    }

    /// Everything the fediverse sent to `account` on the bridge with key
    /// `bridge` (base58), oldest first. Empty until the bridge wrote it.
    #[wasm_bindgen(unchecked_return_type = "InboxEntry[]")]
    pub async fn inbox(&self, bridge: String, account: String) -> Result<JsValue, JsError> {
        let log = self
            .0
            .inbox(&bridge, &account)
            .await
            .map_err(|e| JsError::new(&e))?;
        Ok(parse(serde_json::to_string(&log.entries)?))
    }

    /// Replies to `post` (every note without one) and like/boost counts.
    #[wasm_bindgen(unchecked_return_type = "Reactions")]
    pub async fn reactions(
        &self,
        bridge: String,
        account: String,
        post: Option<String>,
    ) -> Result<JsValue, JsError> {
        let log = self
            .0
            .inbox(&bridge, &account)
            .await
            .map_err(|e| JsError::new(&e))?;
        let r = reactions(&log, post.as_deref());
        let json = serde_json::json!({ "notes": r.notes, "likes": r.likes, "boosts": r.boosts });
        Ok(parse(json.to_string()))
    }

    /// Register `fedlink-delegate` (`fedlink_delegate.wasm`, fetched from
    /// `wasmUrl`) with the node. Needed before the owner-key calls.
    #[wasm_bindgen(js_name = loadDelegate)]
    pub async fn load_delegate(&self, wasm_url: String) -> Result<(), JsError> {
        self.0
            .load_delegate(&wasm_url)
            .await
            .map_err(|e| JsError::new(&e))
    }

    /// The owner key stored in the delegate for this site (base58), if any.
    #[wasm_bindgen(js_name = ownerKey)]
    pub async fn owner_key(&self) -> Result<Option<String>, JsError> {
        self.0.owner_key().await.map_err(|e| JsError::new(&e))
    }

    /// Store the owner's secret key (hex) in the delegate; returns the public key.
    #[wasm_bindgen(js_name = importKey)]
    pub async fn import_key(&self, secret_hex: String) -> Result<String, JsError> {
        self.0
            .import_key(&secret_hex)
            .await
            .map_err(|e| JsError::new(&e))
    }

    /// Append a command to the owner's outbox; returns the new entry's id.
    pub async fn publish(
        &self,
        #[wasm_bindgen(unchecked_param_type = "OutboxCommand")] command: JsValue,
    ) -> Result<String, JsError> {
        let json: String = js_sys::JSON::stringify(&command)
            .map_err(|_| JsError::new("command is not JSON"))?
            .into();
        let command: Command = serde_json::from_str(&json)?;
        self.0.publish(command).await.map_err(|e| JsError::new(&e))
    }
}

impl Default for JsSite {
    fn default() -> Self {
        Self::new()
    }
}
