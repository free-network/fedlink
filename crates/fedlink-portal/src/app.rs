//! The portal page: sign in with Viso, then ask the bridge for a subdomain,
//! accounts and claims, and see the answers come back.

use std::rc::Rc;

use dioxus::prelude::*;
use fedlink_core::portal::{Config, Outcome, OwnedAccount, PersonaState, Request};

use crate::net::{self, Identity, Portal};

const CSS: &str = r#"
body { font: 16px/1.5 system-ui, sans-serif; max-width: 46rem; margin: 2rem auto; padding: 0 1rem; color: #222; }
h1 { margin: 0; }
.brand { display: flex; align-items: center; gap: .8rem; }
.logo { width: 56px; height: 56px; flex: none; }
.logo svg { width: 100%; height: 100%; }
.tag { font-size: 1.1rem; margin-top: .2rem; }
.muted { color: #666; }
.error { color: #b00020; }
.card { border: 1px solid #ddd; border-radius: 6px; padding: .8rem 1rem; margin: 1rem 0; }
.row { display: flex; justify-content: space-between; gap: 1rem; align-items: baseline; flex-wrap: wrap; }
label { display: block; margin: .4rem 0; }
input[type=text], textarea { display: block; width: 100%; box-sizing: border-box; font: inherit; padding: .35rem; }
button { font: inherit; padding: .3rem .8rem; margin-right: .4rem; cursor: pointer; }
button.primary { background: #2a5db0; color: white; border: 1px solid #2a5db0; border-radius: 4px; }
ul.requests { padding-left: 1.2rem; }
@media (prefers-color-scheme: dark) { body { background: #161616; color: #ddd; } .card { border-color: #333; } .muted { color: #999; } }
"#;

#[derive(Clone, PartialEq)]
enum Phase {
    Loading(&'static str),
    Failed(String),
    SignedOut,
    /// Signed in, but the persona has no badge this bridge accepts.
    NoBadge,
    Ready,
}

type Requests = Vec<(String, Request, Option<Outcome>)>;

async fn sleep(ms: i32) {
    let p = js_sys::Promise::new(&mut |resolve, _| {
        let _ = web_sys::window()
            .expect("window")
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(p).await;
}

#[component]
pub fn App() -> Element {
    let mut phase = use_signal(|| Phase::Loading("Connecting to your node…"));
    let mut portal = use_signal(|| None::<Rc<Portal>>);
    let mut identity = use_signal(|| None::<Identity>);
    let mut config = use_signal(|| None::<Config>);
    let mut me = use_signal(|| None::<PersonaState>);
    let mut requests = use_signal(Requests::new);
    let mut notice = use_signal(|| None::<String>);
    // Bumped to poll at once (after sending a request).
    let mut poke = use_signal(|| 0u32);
    // The shell's tab shows its own icon unless told ours.
    let favicon = use_hook(fedlink_core::brand::favicon);
    use_hook({
        let f = favicon.clone();
        move || net::to_shell("favicon", "href", &f)
    });

    use_future(move || async move {
        let p = match net::open().await {
            Ok(p) => Rc::new(p),
            Err(e) => return phase.set(Phase::Failed(e)),
        };
        portal.set(Some(p.clone()));
        let mut id = match p.identity().await {
            Ok(Some(id)) => id,
            Ok(None) => return phase.set(Phase::SignedOut),
            Err(e) => {
                notice.set(Some(e));
                return phase.set(Phase::SignedOut);
            }
        };
        if id.badge.is_none() {
            phase.set(Phase::Loading("Looking for your Viso badge…"));
            match p.find_badge(&mut id).await {
                Ok(true) => {}
                Ok(false) => {
                    identity.set(Some(id));
                    return phase.set(Phase::NoBadge);
                }
                Err(e) => return phase.set(Phase::Failed(e)),
            }
        }
        phase.set(Phase::Loading("Registering with the bridge…"));
        if let Err(e) = p.register(&id).await {
            return phase.set(Phase::Failed(e));
        }
        identity.set(Some(id.clone()));
        phase.set(Phase::Ready);
        loop {
            match p.meta().await {
                Ok((_, _, m)) => config.set(Some(m.config.config)),
                Err(e) => notice.set(Some(e)),
            }
            match p.status(&id).await {
                Ok((state, list)) => {
                    me.set(state);
                    requests.set(list);
                }
                Err(e) => notice.set(Some(e)),
            }
            // Fast while something is unanswered.
            let waiting = requests
                .peek()
                .iter()
                .any(|(_, _, o)| o.as_ref().is_none_or(|o| !o.is_final()));
            let before = *poke.peek();
            for _ in 0..if waiting { 3 } else { 20 } {
                sleep(1000).await;
                if *poke.peek() != before {
                    break;
                }
            }
        }
    });

    let send = move |r: Request| async move {
        let (Some(p), Some(id)) = (portal(), identity()) else {
            return;
        };
        match p.send(&id, &r).await {
            Ok(_) => notice.set(None),
            Err(e) => notice.set(Some(e)),
        }
        poke += 1;
    };

    // The bridge's own config.json until the meta contract answers.
    let domain = config()
        .map(|c| c.domain)
        .or_else(|| portal().map(|p| p.instance.domain.clone()))
        .unwrap_or_default();
    let body = match phase() {
        Phase::Loading(what) => rsx! { p { class: "muted", "{what}" } },
        Phase::Failed(e) => rsx! { p { class: "error", "{e}" } },
        Phase::SignedOut => rsx! {
            div { class: "card",
                p { "Sign in with your Viso persona. A verified badge (GitHub, Google or a Freenet ghostkey) is needed to get accounts here." }
                button {
                    class: "primary",
                    onclick: move |_| async move {
                        if let Some(p) = portal() && let Err(e) = p.sign_in().await {
                            notice.set(Some(e));
                        }
                    },
                    "Sign in with Viso"
                }
            }
        },
        Phase::NoBadge => rsx! {
            div { class: "card",
                p { "Your Viso persona has no verified badge yet. Get one in Viso (GitHub, Google or ghostkey), then reload this page." }
                SignOut { portal, phase }
            }
        },
        Phase::Ready => {
            let state = me().unwrap_or_default();
            rsx! {
                if let Some(c) = config() {
                    p { class: "muted",
                        if c.approvals { "New subdomains and accounts are approved by the bridge's admin." } else { "Requests are carried out at once." }
                    }
                }
                match state.subdomain.clone() {
                    None => rsx! { ClaimSubdomain { domain: domain.clone(), on_send: send } },
                    Some(sub) => rsx! {
                        div { class: "card",
                            div { class: "row",
                                strong { "{sub}.{domain}" }
                                a { href: "https://{sub}.{domain}/", target: "_blank", "public page" }
                            }
                            CreateAccount { on_send: send }
                        }
                    },
                }
                for a in state.accounts.clone() {
                    AccountCard { key: "{a.handle}", account: a, on_send: send }
                }
                ClaimAuthor { on_send: send }
                if !requests().is_empty() {
                    div { class: "card",
                        strong { "Your requests" }
                        ul { class: "requests",
                            for (id, r, o) in requests() {
                                li { key: "{id}", {describe(&r)} " · " span { class: "muted", {outcome(&o)} } }
                            }
                        }
                    }
                }
                SignOut { portal, phase }
            }
        }
    };

    rsx! {
        document::Style { {CSS} }
        document::Link { rel: "icon", href: favicon }
        main {
            div { class: "brand",
                div { class: "logo", aria_hidden: "true", dangerous_inner_html: fedlink_core::brand::LOGO_SVG }
                h1 { "Feds? No, federation." }
            }
            p { class: "tag", "Give your Freenet presence an ActivityPub (Mastodon-compatible) presence on the internet." }
            if let Some(n) = notice() {
                p { class: "error", "{n}" }
            }
            {body}
        }
    }
}

fn describe(r: &Request) -> String {
    match r {
        Request::ClaimSubdomain { name } => format!("subdomain {name}"),
        Request::CreateAccount { name, .. } => format!("new account {name}"),
        Request::UpdateProfile { handle, .. } => format!("profile of {handle}"),
        Request::DeleteAccount { handle } => format!("delete {handle}"),
        Request::LinkSources { handle, .. } => format!("sources of {handle}"),
        Request::ClaimAuthor { handle } => format!("claim {handle}"),
    }
}

fn outcome(o: &Option<Outcome>) -> String {
    match o {
        None => "sent, waiting for the bridge".into(),
        Some(Outcome::Pending) => "waiting for the admin".into(),
        Some(Outcome::Done { detail }) => format!("done: {detail}"),
        Some(Outcome::Rejected { reason }) => format!("rejected: {reason}"),
        Some(Outcome::Failed { error }) => format!("failed: {error}"),
    }
}

fn opt(s: String) -> Option<String> {
    let s = s.trim().to_owned();
    (!s.is_empty()).then_some(s)
}

#[component]
fn SignOut(portal: Signal<Option<Rc<Portal>>>, phase: Signal<Phase>) -> Element {
    rsx! {
        button {
            onclick: move |_| async move {
                if let Some(p) = portal() {
                    let _ = p.sign_out().await;
                }
                phase.set(Phase::SignedOut);
            },
            "Sign out"
        }
    }
}

#[component]
fn ClaimSubdomain(domain: String, on_send: EventHandler<Request>) -> Element {
    let mut name = use_signal(String::new);
    rsx! {
        form { class: "card",
            onsubmit: move |e: FormEvent| {
                e.prevent_default();
                on_send.call(Request::ClaimSubdomain { name: name().trim().to_owned() });
            },
            label { "Choose your subdomain (a-z, 0-9, _): your accounts will be @name@" strong { "{name}.{domain}" }
                input { r#type: "text", value: "{name}", oninput: move |e| name.set(e.value()) }
            }
            button { class: "primary", r#type: "submit", "Ask for it" }
        }
    }
}

#[component]
fn CreateAccount(on_send: EventHandler<Request>) -> Element {
    let mut name = use_signal(String::new);
    let mut display = use_signal(String::new);
    rsx! {
        form {
            onsubmit: move |e: FormEvent| {
                e.prevent_default();
                on_send.call(Request::CreateAccount {
                    name: name().trim().to_owned(),
                    display_name: opt(display()),
                    summary: None,
                });
            },
            label { "New account name (a-z, 0-9, _)"
                input { r#type: "text", value: "{name}", oninput: move |e| name.set(e.value()) }
            }
            label { "Display name"
                input { r#type: "text", value: "{display}", oninput: move |e| display.set(e.value()) }
            }
            button { class: "primary", r#type: "submit", "Create account" }
        }
    }
}

#[component]
fn ClaimAuthor(on_send: EventHandler<Request>) -> Element {
    let mut handle = use_signal(String::new);
    rsx! {
        form { class: "card",
            onsubmit: move |e: FormEvent| {
                e.prevent_default();
                on_send.call(Request::ClaimAuthor { handle: handle().trim().to_owned() });
            },
            label { "Is an account the bridge made from a Freenet contract (a River room, a feed, …) yours? Claim it by handle:"
                input { r#type: "text", value: "{handle}", placeholder: "@you@room.bridge.example", oninput: move |e| handle.set(e.value()) }
            }
            button { r#type: "submit", "Claim" }
        }
    }
}

#[component]
fn AccountCard(account: OwnedAccount, on_send: EventHandler<Request>) -> Element {
    let a = account.clone();
    let mut display = use_signal(|| a.display_name.clone().unwrap_or_default());
    let mut summary = use_signal(|| a.summary.clone().unwrap_or_default());
    let mut enabled = use_signal(|| a.enabled);
    let mut site = use_signal(|| a.site.clone().unwrap_or_default());
    let mut feed = use_signal(|| a.feed_path.clone().unwrap_or_default());
    let mut owner = use_signal(|| a.owner_key.clone().unwrap_or_default());
    let mut contract = use_signal(|| a.contract.clone().unwrap_or_default());
    let mut confirm = use_signal(|| false);
    let handle = a.handle.clone();
    let (h1, h2, h3) = (handle.clone(), handle.clone(), handle.clone());
    rsx! {
        div { class: "card",
            div { class: "row",
                strong { "{a.handle}" }
                span { class: "muted", "{a.posts} posts · {a.followers} followers" if a.claimed { " · claimed" } }
            }
            form {
                onsubmit: move |e: FormEvent| {
                    e.prevent_default();
                    on_send.call(Request::UpdateProfile {
                        handle: h1.clone(),
                        display_name: opt(display()),
                        summary: opt(summary()),
                        enabled: enabled(),
                    });
                },
                label { "Display name" input { r#type: "text", value: "{display}", oninput: move |e| display.set(e.value()) } }
                label { "Profile text (HTML)" textarea { rows: 2, value: "{summary}", oninput: move |e| summary.set(e.value()) } }
                if !a.claimed {
                    label { input { r#type: "checkbox", checked: enabled(), onchange: move |e| enabled.set(e.checked()) } " Enabled" }
                }
                button { r#type: "submit", "Save profile" }
            }
            if !a.claimed {
                form {
                    onsubmit: move |e: FormEvent| {
                        e.prevent_default();
                        on_send.call(Request::LinkSources {
                            handle: h2.clone(),
                            site: opt(site()),
                            feed_path: opt(feed()),
                            owner_key: opt(owner()),
                            contract: opt(contract()),
                        });
                    },
                    label { "Freenet website (contract id)" input { r#type: "text", value: "{site}", oninput: move |e| site.set(e.value()) } }
                    label { "Feed path inside the website" input { r#type: "text", value: "{feed}", placeholder: "feed.xml", oninput: move |e| feed.set(e.value()) } }
                    label { "Owner public key (posts from its outbox)" input { r#type: "text", value: "{owner}", oninput: move |e| owner.set(e.value()) } }
                    p { class: "muted", "Or instead of those:" }
                    label {
                        "A Freenet contract of yours to extract: a Freebird or Radica feed, a Pixie album, a website"
                        if let Some(k) = &a.kind { span { class: "muted", " (now: {k})" } }
                        input { r#type: "text", value: "{contract}", oninput: move |e| contract.set(e.value()) }
                    }
                    button { r#type: "submit", "Save sources" }
                }
            }
            if confirm() {
                button { onclick: move |_| on_send.call(Request::DeleteAccount { handle: h3.clone() }),
                    if a.claimed { "Really release it" } else { "Really delete it" }
                }
                button { onclick: move |_| confirm.set(false), "Keep" }
            } else {
                button { onclick: move |_| confirm.set(true), if a.claimed { "Release" } else { "Delete" } }
            }
        }
    }
}
