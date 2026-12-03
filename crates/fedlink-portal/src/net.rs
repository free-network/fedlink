//! Everything the portal does on Freenet: its sign-in kept in fedlink-delegate,
//! the meta contract found through the bridge's pointer, and the encrypted
//! request and response logs (`fedlink_core::portal`).

use ed25519_dalek::{SigningKey, VerifyingKey};
use fedlink_core::delegate::{Request as Ask, Response as Reply};
use fedlink_core::portal::{
    ACCOUNT_PREFIX, Answer, BAN, DEVICES, MetaState, Outcome, PersonaState, REQUESTS, Registration,
    Request, SUBDOMAIN, Sealed, meta_params, meta_pointer_id, meta_pointer_params, responses_name,
};
use fedlink_core::{CONTRACT_WASM, Entry, Log, params, parse_key, read, write};
use fedlink_meta_contract::{AnyCredential, MetaDelta};
use fedlink_site::Site;
use freenet_migrate::pointer::PointerRecord;
use freenet_stdlib::prelude::{ContractKey, Parameters};
use serde::{Deserialize, Serialize};
use viso_auth::{Badge, Cert, Credential};
use wasm_bindgen::JsValue;

/// Viso's site (its connect flow) and identity contract code (Viso's docs).
const VISO_SITE: &str = "GzHy3jnEtj26EoGqMsBpoawcY378hK9kp91rTcNYiAac";
const VISO_IDENTITY_CODE_HASH: &str = "3DWnYfkZE9BZrAjNNpSWcYKk5wJ3bhSHWfrjksfEztkg";

/// What the bridge baked into this page (`config.json`).
#[derive(Deserialize, Clone, PartialEq)]
pub struct Instance {
    pub bridge: String,
    pub domain: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Identity {
    pub persona: [u8; 32],
    pub app_secret: [u8; 32],
    pub cert: Cert,
    pub badge: Option<Badge>,
    /// What the user called this device when signing in.
    #[serde(default)]
    pub device: String,
}

impl Identity {
    pub fn app(&self) -> SigningKey {
        SigningKey::from_bytes(&self.app_secret)
    }
}

/// The one value this page keeps in fedlink-delegate.
#[derive(Serialize, Deserialize)]
enum Stored {
    /// A Viso sign-in under way.
    Pending {
        challenge: String,
        app_secret: [u8; 32],
        base: String,
        #[serde(default)]
        device: String,
    },
    SignedIn(Identity),
}

pub struct Portal {
    pub site: Site,
    pub instance: Instance,
    pub bridge: VerifyingKey,
    /// `/v1/contract/web/<id>/`: what sign-ins are bound to.
    pub app_path: String,
}

fn window() -> web_sys::Window {
    web_sys::window().expect("a browser window")
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    window()
        .crypto()
        .and_then(|c| c.get_random_values_with_u8_array(&mut b))
        .expect("the browser's RNG");
    b
}

fn now_ms() -> u64 {
    js_sys::Date::now() as u64
}

fn app_path() -> String {
    let path = window().location().pathname().unwrap_or_default();
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["", v, "contract", "web", id, ..] => format!("/{v}/contract/web/{id}/"),
        _ => path,
    }
}

pub async fn open() -> Result<Portal, String> {
    let instance: Instance = gloo_net::http::Request::get("config.json")
        .send()
        .await
        .map_err(|e| format!("reading config.json: {e}"))?
        .json()
        .await
        .map_err(|e| format!("reading config.json: {e}"))?;
    let bridge = parse_key(&instance.bridge).map_err(|e| e.to_string())?;
    let site = Site::new();
    site.load_delegate("fedlink_delegate.wasm").await?;
    Ok(Portal {
        site,
        instance,
        bridge,
        app_path: app_path(),
    })
}

impl Portal {
    async fn stored(&self) -> Result<Option<Stored>, String> {
        match self.site.ask(&Ask::Load).await? {
            Reply::Value { value: Some(v) } => Ok(serde_json::from_slice(&v).ok()),
            Reply::Value { value: None } => Ok(None),
            other => Err(format!("unexpected answer {other:?}")),
        }
    }

    async fn store(&self, s: Option<&Stored>) -> Result<(), String> {
        let value = s.map(|s| serde_json::to_vec(s).expect("serializes"));
        match self.site.ask(&Ask::Store { value }).await? {
            Reply::Value { .. } => Ok(()),
            other => Err(format!("could not save the sign-in: {other:?}")),
        }
    }

    /// The signed-in identity, finishing a Viso sign-in this page started.
    pub async fn identity(&self) -> Result<Option<Identity>, String> {
        let q = web_sys::UrlSearchParams::new_with_str(
            &window().location().search().unwrap_or_default(),
        )
        .map_err(|_| "bad address")?;
        let stored = self.stored().await?;
        let result = match (q.get("viso").as_deref(), stored) {
            (
                Some("ok"),
                Some(Stored::Pending {
                    challenge,
                    app_secret,
                    base,
                    device,
                }),
            ) => self
                .finish(&q, challenge, app_secret, base, device)
                .await
                .map(Some),
            (Some("denied"), _) => Err("sign-in cancelled in Viso".into()),
            (_, Some(Stored::SignedIn(id))) => Ok(Some(id)),
            _ => Ok(None),
        };
        if q.get("viso").is_some() {
            // Drop Viso's answer from the address bar.
            let l = window().location();
            let clean = l.pathname().unwrap_or_default();
            if let Ok(h) = window().history() {
                let _ = h.replace_state_with_url(&JsValue::NULL, "", Some(&clean));
            }
        }
        result
    }

    async fn finish(
        &self,
        q: &web_sys::UrlSearchParams,
        pending: String,
        app_secret: [u8; 32],
        base: String,
        device: String,
    ) -> Result<Identity, String> {
        let field = |k: &str| q.get(k).ok_or(format!("Viso's answer lacks {k}"));
        let challenge = field("challenge")?;
        if challenge != pending {
            return Err("Viso answered another sign-in".into());
        }
        let ts: u64 = field("ts")?.parse().map_err(|_| "bad ts")?;
        if now_ms().abs_diff(ts) > 10 * 60 * 1000 {
            return Err("Viso's answer is stale".into());
        }
        let persona: [u8; 32] = hex::decode(field("pk")?)
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or("bad persona key")?;
        let cert = Cert {
            base,
            challenge,
            ts,
            sig: field("sig")?,
        };
        let app = SigningKey::from_bytes(&app_secret);
        if viso_auth::owner_app_key(&persona, &self.app_path, &cert)? != app.verifying_key() {
            return Err("Viso signed for another app key".into());
        }
        let id = Identity {
            persona,
            app_secret,
            cert,
            badge: None,
            device,
        };
        self.store(Some(&Stored::SignedIn(id.clone()))).await?;
        Ok(id)
    }

    /// Starts "Sign in with Viso": a fresh app key, then Viso's connect page.
    /// `device`: what the user calls this device.
    pub async fn sign_in(&self, device: &str) -> Result<(), String> {
        let app = SigningKey::from_bytes(&random());
        let challenge = format!(
            "wd1.{}.{}",
            hex::encode(app.verifying_key().as_bytes()),
            hex::encode(random::<16>())
        );
        let l = window().location();
        let origin = l.origin().unwrap_or_default();
        let base = format!("{origin}{}", l.pathname().unwrap_or_default());
        self.store(Some(&Stored::Pending {
            challenge: challenge.clone(),
            app_secret: app.to_bytes(),
            base: base.clone(),
            device: device.trim().to_owned(),
        }))
        .await?;
        let ret = js_sys::encode_uri_component(&base);
        navigate(&format!(
            "{origin}/v1/contract/web/{VISO_SITE}/?connect=v1&challenge={challenge}&return={ret}"
        ));
        Ok(())
    }

    pub async fn sign_out(&self) -> Result<(), String> {
        self.store(None).await
    }

    /// Looks for a badge in the persona's Viso identity, as the meta contract
    /// will check it. Saves and returns whether one was found.
    pub async fn find_badge(&self, id: &mut Identity) -> Result<bool, String> {
        use viso_core::state::{IdentityParamsV1, IdentityStateV1, check_slot};
        let pk = VerifyingKey::from_bytes(&id.persona).map_err(|e| e.to_string())?;
        let params = viso_core::to_cbor(&IdentityParamsV1 {
            version: 1,
            pubkey: pk,
        })
        .map_err(|e| e.to_string())?;
        let key = ContractKey::from_params(VISO_IDENTITY_CODE_HASH, Parameters::from(params))
            .map_err(|e| e.to_string())?;
        let Some(bytes) = self.site.get(*key.id()).await? else {
            return Ok(false);
        };
        let state: IdentityStateV1 = viso_core::from_cbor(&bytes).map_err(|e| e.to_string())?;
        let slot = |name: &str| {
            state
                .slots
                .get(name)
                .filter(|s| check_slot(s, name, &pk).is_ok() && !s.bytes.is_empty())
                .map(|s| s.bytes.clone())
        };
        let badges = [
            slot("poh:github").map(Badge::Poh),
            slot("poh:google").map(Badge::Poh),
            slot("ghostkey").map(Badge::Ghostkey),
        ];
        for badge in badges.into_iter().flatten() {
            let c = Credential {
                persona: id.persona,
                cert: id.cert.clone(),
                badge: badge.clone(),
            };
            if c.check(&self.app_path).is_ok() {
                id.badge = Some(badge);
                self.store(Some(&Stored::SignedIn(id.clone()))).await?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The meta contract: its key, parameters and state, found through the
    /// bridge's pointer.
    ///
    /// ponytail: the pointer's current record is trusted once its signature
    /// checks; no anti-rollback floor is kept between visits.
    pub async fn meta(&self) -> Result<(ContractKey, Vec<u8>, MetaState), String> {
        let pointer = self
            .site
            .get(meta_pointer_id(&self.bridge))
            .await?
            .ok_or("the bridge has not published its meta pointer yet")?;
        let record = PointerRecord::decode(&pointer).map_err(|e| e.to_string())?;
        record
            .verify(&meta_pointer_params(&self.bridge), &self.bridge)
            .map_err(|e| e.to_string())?;
        let params = meta_params(&self.bridge, &self.app_path);
        let code = bs58::encode(record.code_hash).into_string();
        let key = ContractKey::from_params(&code, Parameters::from(params.clone()))
            .map_err(|e| e.to_string())?;
        let state = self
            .site
            .get(*key.id())
            .await?
            .ok_or("the bridge has not published its meta contract yet")?;
        let meta = serde_json::from_slice(&state).map_err(|e| e.to_string())?;
        Ok((key, params, meta))
    }

    /// Registers this app key with the meta contract, after making sure its
    /// request log exists (so the bridge can subscribe to it at once).
    /// `again`: also put the whole meta state with it, which the network
    /// passes on even when this node's copy has it already (an update the
    /// bridge's node missed; the contract drops repeats).
    pub async fn register(&self, id: &Identity, again: bool) -> Result<(), String> {
        let app = id.app();
        let requests = *fedlink_core::contract_key(&app.verifying_key(), REQUESTS).id();
        if self.site.get(requests).await?.is_none() {
            let state =
                write(&Log::<Sealed>::default(), &app, REQUESTS, 1).map_err(|e| e.to_string())?;
            self.site
                .put(CONTRACT_WASM, params(&app.verifying_key(), REQUESTS), state)
                .await?;
        }
        let (key, params, meta) = self.meta().await?;
        // Without a badge the certificate alone: enough for all but a subdomain.
        let credential = match id.badge.clone() {
            Some(badge) => AnyCredential::Badged(Credential {
                persona: id.persona,
                cert: id.cert.clone(),
                badge,
            }),
            None => AnyCredential::Bare {
                persona: id.persona,
                cert: id.cert.clone(),
            },
        };
        let credential = serde_json::to_vec(&credential).map_err(|e| e.to_string())?;
        if !again
            && meta
                .registrations
                .iter()
                .any(|r| r.credential == credential)
        {
            return Ok(());
        }
        let registration = Registration::new(credential, &app, &params);
        if again {
            let mut meta = meta;
            if !meta
                .registrations
                .iter()
                .any(|r| r.credential == registration.credential)
            {
                meta.registrations.push(registration.clone());
            }
            let state = serde_json::to_vec(&meta).map_err(|e| e.to_string())?;
            self.site.put_again(*key.id(), state).await?;
            return Ok(());
        }
        let delta = MetaDelta {
            config: None,
            registrations: vec![registration],
        };
        self.site
            .update(key, serde_json::to_vec(&delta).map_err(|e| e.to_string())?)
            .await
    }

    /// Writes this sign-in's request log again under the next version: for
    /// requests the bridge's node missed. The same bytes again would change
    /// nothing anywhere and go no further; a new version is a change every
    /// node passes on to its subscribers, the bridge's node among them.
    pub async fn resend_requests(&self, id: &Identity) -> Result<(), String> {
        let app = id.app();
        let (version, log) = self.request_log(&app).await?;
        let state = write(&log, &app, REQUESTS, version + 1).map_err(|e| e.to_string())?;
        self.site
            .put(CONTRACT_WASM, params(&app.verifying_key(), REQUESTS), state)
            .await
    }

    async fn request_log(&self, app: &SigningKey) -> Result<(u64, Log<Sealed>), String> {
        let id = *fedlink_core::contract_key(&app.verifying_key(), REQUESTS).id();
        let state = self.site.get(id).await?.unwrap_or_default();
        read::<Sealed>(&state, &app.verifying_key(), REQUESTS).map_err(|e| e.to_string())
    }

    /// Appends a request; returns its id.
    pub async fn send(&self, id: &Identity, request: &Request) -> Result<String, String> {
        let app = id.app();
        let (version, mut log) = self.request_log(&app).await?;
        let entry = hex::encode(random::<16>());
        log.entries.push(Entry {
            id: entry.clone(),
            at: now_ms() / 1000,
            item: Sealed::seal(request, &app, &self.bridge, random()),
        });
        let state = write(&log, &app, REQUESTS, version + 1).map_err(|e| e.to_string())?;
        self.site
            .put(CONTRACT_WASM, params(&app.verifying_key(), REQUESTS), state)
            .await?;
        Ok(entry)
    }

    /// Watches this device's response shard: `changes` yields when the
    /// bridge rewrites it. Call again now and then: a lost connection ends it.
    pub async fn watch(&self, id: &Identity) -> Result<(), String> {
        let name = responses_name(&id.app().verifying_key());
        self.site
            .subscribe(*fedlink_core::contract_key(&self.bridge, &name).id())
            .await
    }

    pub fn changes(
        &self,
    ) -> futures::channel::mpsc::UnboundedReceiver<freenet_stdlib::prelude::ContractInstanceId>
    {
        self.site.changes()
    }

    /// The persona as the bridge sees it, and every request of the persona
    /// (from any of its sign-ins) with its outcome (`None`: not answered yet),
    /// newest first.
    pub async fn status(
        &self,
        id: &Identity,
    ) -> Result<
        (
            Option<PersonaState>,
            Vec<(String, Request, Option<Outcome>)>,
        ),
        String,
    > {
        let app = id.app();
        let name = responses_name(&app.verifying_key());
        let state = self
            .site
            .get(*fedlink_core::contract_key(&self.bridge, &name).id())
            .await?
            .unwrap_or_default();
        let (_, responses) =
            read::<Sealed>(&state, &self.bridge, &name).map_err(|e| e.to_string())?;
        // The persona's state comes in parts; any part makes it known.
        let mut persona: Option<PersonaState> = None;
        let mut list = Vec::new();
        for e in responses.entries {
            let open = |e: &Entry<Sealed>| e.item.open::<serde_json::Value>(&app, &self.bridge);
            if e.id == SUBDOMAIN {
                persona.get_or_insert_default().subdomain = open(&e)
                    .ok()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .flatten();
            } else if e.id == DEVICES {
                persona.get_or_insert_default().devices = open(&e)
                    .ok()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
            } else if e.id == BAN {
                persona.get_or_insert_default().banned = open(&e)
                    .ok()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .flatten();
            } else if e.id.starts_with(ACCOUNT_PREFIX) {
                if let Some(a) = open(&e).ok().and_then(|v| serde_json::from_value(v).ok()) {
                    persona.get_or_insert_default().accounts.push(a);
                }
            } else if let Ok(a) = e.item.open::<Answer>(&app, &self.bridge) {
                list.push((e.at, e.id, a.request, Some(a.outcome)));
            }
        }
        // This sign-in's requests the bridge has not answered yet. Both ends
        // derive the same key: the page reads its own requests too.
        let (_, log) = self.request_log(&app).await?;
        for e in log.entries {
            if !list.iter().any(|(_, id, ..)| *id == e.id)
                && let Ok(r) = e.item.open::<Request>(&app, &self.bridge)
            {
                list.push((e.at, e.id, r, None));
            }
        }
        list.sort_by_key(|e| std::cmp::Reverse(e.0));
        Ok((
            persona,
            list.into_iter().map(|(_, id, r, o)| (id, r, o)).collect(),
        ))
    }
}

impl Portal {
    /// This device's outbox for account `name` (stored name): its posts,
    /// newest first, without the ones it deleted.
    pub async fn my_posts(
        &self,
        id: &Identity,
        name: &str,
    ) -> Result<Vec<(String, String)>, String> {
        let app = id.app();
        let (_, log) = self.portal_outbox(&app, name).await?;
        let deleted: Vec<&str> = log
            .entries
            .iter()
            .filter_map(|e| match &e.item {
                fedlink_core::Command::Delete { post } => Some(post.as_str()),
                _ => None,
            })
            .collect();
        let mut posts: Vec<(String, String)> = log
            .entries
            .iter()
            .filter(|e| !deleted.contains(&e.id.as_str()))
            .filter_map(|e| match &e.item {
                fedlink_core::Command::Post { content, .. } => {
                    Some((e.id.clone(), content.clone()))
                }
                _ => None,
            })
            .collect();
        posts.reverse();
        Ok(posts)
    }

    async fn portal_outbox(
        &self,
        app: &SigningKey,
        name: &str,
    ) -> Result<(u64, Log<fedlink_core::Command>), String> {
        let shard = fedlink_core::portal::portal_outbox_name(name);
        let state = self
            .site
            .get(*fedlink_core::contract_key(&app.verifying_key(), &shard).id())
            .await?
            .unwrap_or_default();
        read::<fedlink_core::Command>(&state, &app.verifying_key(), &shard)
            .map_err(|e| e.to_string())
    }

    /// Appends `command` to this device's outbox for account `name`; the
    /// bridge posts it (if the account posts what is written here).
    pub async fn write(
        &self,
        id: &Identity,
        name: &str,
        command: fedlink_core::Command,
    ) -> Result<(), String> {
        let app = id.app();
        let shard = fedlink_core::portal::portal_outbox_name(name);
        let (version, mut log) = self.portal_outbox(&app, name).await?;
        log.entries.push(Entry {
            id: hex::encode(random::<16>()),
            at: now_ms() / 1000,
            item: command,
        });
        let state = write(&log, &app, &shard, version + 1).map_err(|e| e.to_string())?;
        self.site
            .put(CONTRACT_WASM, params(&app.verifying_key(), &shard), state)
            .await
    }
}

impl Portal {
    /// Reads every source from the network with the bridge's own code
    /// (`fedlink_extract`): what each holds, or why it does not work.
    pub async fn test_sources(
        &self,
        s: &fedlink_core::portal::SourceSpec,
    ) -> Result<Vec<String>, String> {
        use freenet_stdlib::prelude::ContractInstanceId;
        use std::str::FromStr;
        let instance = |id: &str| {
            ContractInstanceId::from_str(id).map_err(|e| format!("contract id {id}: {e}"))
        };
        let found = |what: String, f: fedlink_extract::Found| {
            let mut line = format!("{what}: {} posts", f.posts);
            if let Some(n) = f.newest.first() {
                line.push_str(&format!(", newest \u{201c}{n}\u{201d}"));
            }
            line
        };
        let mut lines = Vec::new();
        if s.portal {
            lines.push("Posts written here, from any of your devices".into());
        }
        match (&s.site, &s.feed_path) {
            (Some(site), Some(path)) => {
                let state = self
                    .site
                    .get(instance(site)?)
                    .await?
                    .ok_or(format!("the website {site} is not on the network"))?;
                let f = fedlink_extract::check_website(&state, path)
                    .map_err(|e| format!("the website's feed: {e:#}"))?;
                lines.push(found(format!("Feed {path}"), f));
            }
            (Some(_), None) => return Err("give the feed's path inside the website".into()),
            (None, Some(_)) => return Err("give the website's contract id".into()),
            (None, None) => {}
        }
        if let Some(owner) = &s.owner_key {
            let state = match parse_key(owner) {
                Ok(k) => {
                    let id = *fedlink_core::contract_key(&k, fedlink_core::OUTBOX).id();
                    self.site.get(id).await?
                }
                Err(_) => None,
            };
            let f = fedlink_extract::check_outbox(state.as_deref(), owner)
                .map_err(|e| format!("the outbox: {e:#}"))?;
            lines.push(if f.posts == 0 {
                "Outbox: empty so far (your first post creates it)".into()
            } else {
                found("Outbox".into(), f)
            });
        }
        if let Some(contract) = &s.contract {
            let (state, params, code_hash) = self
                .site
                .get_contract(instance(contract)?)
                .await?
                .ok_or(format!("the contract {contract} is not on the network"))?;
            let (kind, f) = fedlink_extract::check_contract(contract, &code_hash, &state, &params)
                .map_err(|e| format!("{e:#}"))?;
            lines.push(found(kind, f));
        }
        if lines.is_empty() {
            return Err("fill in a source first".into());
        }
        Ok(lines)
    }
}

/// Tells the node's shell (our parent frame, if any) `{__freenet_shell__, type, field}`.
pub fn to_shell(kind: &str, field: &str, value: &str) {
    let w = window();
    if let Some(parent) = w.parent().ok().flatten()
        && !js_sys::Object::is(&parent, &w)
    {
        let msg = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&msg, &"__freenet_shell__".into(), &true.into());
        let _ = js_sys::Reflect::set(&msg, &"type".into(), &kind.into());
        let _ = js_sys::Reflect::set(&msg, &field.into(), &value.into());
        // A sandboxed frame cannot know its parent's origin; the shell
        // checks the sender instead.
        let _ = parent.post_message(&msg, "*");
    }
}

/// Inside the Freenet shell's iframe, the shell navigates for us.
fn navigate(url: &str) {
    let w = window();
    let framed = w
        .parent()
        .ok()
        .flatten()
        .is_some_and(|p| !js_sys::Object::is(&p, &w));
    if framed {
        to_shell("navigate", "href", url);
    } else {
        let _ = w.location().set_href(url);
    }
}
