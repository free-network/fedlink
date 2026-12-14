//! The portal page: sign in with Viso, then ask the bridge for a subdomain,
//! accounts and claims, and see the answers come back.

use std::rc::Rc;

use dioxus::prelude::*;
use fedlink_core::brand;
use fedlink_core::portal::{Config, Outcome, OwnedAccount, PersonaState, Request, SourceSpec};

use crate::net::{self, Identity, Portal};

const SIGN_IN_WAIT: &str = "Waiting for the bridge to answer this sign-in…";
/// Shown while the bridge has not seen something yet: the page resends it.
const SLOW_NOTE: &str = "If your request takes longer, keep the page open, as it rebroadcasts the event automatically in an attempt to reach the server. If it takes longer it's due to freenet, as the server responds pretty quickly. I'm working on fixing this somehow.";

#[derive(Clone, PartialEq)]
enum Phase {
    Loading(&'static str),
    Failed(String),
    SignedOut,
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
fn Spinner() -> Element {
    rsx! { span { class: "spinner", aria_hidden: "true" } }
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
    // A request is being written to the node.
    let mut sending = use_signal(|| false);
    // What to call this device when signing in.
    let mut device_name = use_signal(|| String::from("My browser"));
    // Bumped to poll at once (after sending a request).
    let mut poke = use_signal(|| 0u32);
    // The shell's tab shows its own icon unless told ours.
    let favicon = use_hook(brand::favicon);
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
            // None found: signed in all the same, just without a subdomain.
            if let Err(e) = p.find_badge(&mut id).await {
                return phase.set(Phase::Failed(e));
            }
        }
        phase.set(Phase::Loading("Registering with the bridge…"));
        if let Err(e) = p.register(&id, false).await {
            return phase.set(Phase::Failed(e));
        }
        identity.set(Some(id.clone()));
        // Ready once the bridge has written this device's first status
        // (a new account's says only that there is nothing yet): until
        // then its node has not seen the registration, and requests would
        // wait unread.
        phase.set(Phase::Loading(SIGN_IN_WAIT));
        // The bridge pushes changes to this device's response shard.
        let mut changes = p.changes();
        let mut round = 0u32;
        loop {
            round += 1;
            // Again each round: a lost connection ends a subscription.
            let _ = p.watch(&id).await;
            match p.meta().await {
                Ok((_, _, m)) => config.set(Some(m.config.config)),
                Err(e) => notice.set(Some(e)),
            }
            match p.status(&id).await {
                Ok((state, list)) => {
                    let me_key = fedlink_core::key_to_string(&id.app().verifying_key());
                    let unnamed = state.as_ref().is_some_and(|s| {
                        s.devices
                            .iter()
                            .any(|d| d.app_key == me_key && d.name.is_none())
                    });
                    let asked = list
                        .iter()
                        .any(|(_, r, _)| matches!(r, Request::NameDevice { .. }));
                    if unnamed && !asked && !id.device.is_empty() {
                        let _ = p
                            .send(
                                &id,
                                &Request::NameDevice {
                                    name: id.device.clone(),
                                },
                            )
                            .await;
                    }
                    // The bridge has not answered this device yet, or a
                    // request: maybe its node missed the update. Put it again
                    // now and then (every 10 rounds: 30 s while waiting).
                    if state.is_none() && round.is_multiple_of(10) {
                        let _ = p.register(&id, true).await;
                    }
                    if round % 10 == 5 && list.iter().any(|(_, _, o)| o.is_none()) {
                        let _ = p.resend_requests(&id).await;
                    }
                    if state.is_some() && !matches!(*phase.peek(), Phase::Ready) {
                        phase.set(Phase::Ready);
                    }
                    me.set(state);
                    requests.set(list);
                }
                Err(e) => notice.set(Some(e)),
            }
            // Fast while something is unanswered.
            let waiting = me.peek().is_none()
                || requests
                    .peek()
                    .iter()
                    .any(|(_, _, o)| o.as_ref().is_none_or(|o| !o.is_final()));
            let before = *poke.peek();
            for _ in 0..if waiting { 3 } else { 20 } {
                sleep(1000).await;
                // Pushed by the bridge: refresh now.
                if changes.try_recv().is_ok() {
                    while changes.try_recv().is_ok() {}
                    break;
                }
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
        sending.set(true);
        match p.send(&id, &r).await {
            Ok(_) => notice.set(None),
            Err(e) => notice.set(Some(e)),
        }
        sending.set(false);
        poke += 1;
    };

    // The bridge's own config.json until the meta contract answers.
    let domain = config()
        .map(|c| c.domain)
        .or_else(|| portal().map(|p| p.instance.domain.clone()))
        .unwrap_or_default();
    let busy = sending();
    let body = match phase() {
        Phase::Loading(what) => rsx! {
            div { class: "loading", span { class: "spinner big", aria_hidden: "true" } "{what}" }
            if what == SIGN_IN_WAIT {
                p { class: "muted", {SLOW_NOTE} }
            }
        },
        Phase::Failed(e) => rsx! { p { class: "alert", role: "alert", "{e}" } },
        Phase::SignedOut => rsx! {
            section { class: "card",
                div { class: "card-header", h2 { "Sign in" } }
                p { style: "margin-top: 0", "Sign in with your Viso persona. A subdomain of your own needs a verified badge on it (GitHub, Google or a Freenet ghostkey); claiming an account the bridge already made does not." }
                label { "Name this device"
                    span { class: "hint", "Each sign-in is a device; you can unlink devices later" }
                    input { r#type: "text", value: "{device_name}", oninput: move |e| device_name.set(e.value()) }
                }
                div { class: "actions", style: "margin-top: 1rem",
                    button {
                        class: "primary",
                        disabled: device_name().trim().is_empty(),
                        onclick: move |_| async move {
                            if let Some(p) = portal()
                                && let Err(e) = p.sign_in(&device_name()).await
                            {
                                notice.set(Some(e));
                            }
                        },
                        "Sign in with Viso"
                    }
                }
            }
        },
        Phase::Ready => {
            let state = me().unwrap_or_default();
            // A subdomain request still unanswered or waiting for the admin.
            let asking = requests().into_iter().find_map(|(_, r, o)| match (r, o) {
                (Request::ClaimSubdomain { name }, None) => Some((name, false)),
                (
                    Request::ClaimSubdomain { name },
                    Some(Outcome::Pending | Outcome::Appealed { .. }),
                ) => Some((name, true)),
                _ => None,
            });
            // Requests not answered yet (or waiting for the admin), per element.
            let open: Vec<Request> = requests()
                .into_iter()
                .filter(|(_, _, o)| {
                    matches!(o, None | Some(Outcome::Pending | Outcome::Appealed { .. }))
                })
                .map(|(_, r, _)| r)
                .collect();
            let creating = open
                .iter()
                .find(|r| matches!(r, Request::CreateAccount { .. }))
                .map(action);
            let claiming = open
                .iter()
                .find(|r| matches!(r, Request::ClaimAuthor { .. }))
                .map(action);
            let on_account = |h: &str| {
                open.iter()
                    .find(|r| match r {
                        Request::UpdateProfile { handle, .. }
                        | Request::SetAliases { handle, .. }
                        | Request::DeleteAccount { handle } => handle == h,
                        _ => false,
                    })
                    .map(action)
            };
            // Sent but not yet seen by the bridge: delivery is Freenet's part.
            let unseen = requests().iter().any(|(_, _, o)| o.is_none());
            rsx! {
                if unseen {
                    p { class: "muted", {SLOW_NOTE} }
                }
                if let Some(reason) = state.banned.clone() {
                    div { class: "dev-warning banned", role: "alert",
                        span { class: "icon", aria_hidden: "true", "!" }
                        div {
                            strong { "You are banned from this bridge" }
                            "Reason: {reason}"
                            br {}
                            span { "Your accounts are turned off and new requests are refused. Ask the bridge's admin if you think this is a mistake." }
                        }
                    }
                } else {
                match (state.subdomain.clone(), asking) {
                    (None, Some((name, pending))) => rsx! {
                        section { class: "card",
                            div { class: "loading", style: "padding: .25rem 0",
                                span { class: "spinner big", aria_hidden: "true" }
                                span {
                                    strong { "Asking for subdomain {name}.{domain}…" }
                                    br {}
                                    span { class: "muted",
                                        if pending { "Waiting for the bridge's admin to approve it." } else { "Waiting for the bridge." }
                                    }
                                }
                            }
                        }
                    },
                    (None, None) if identity().is_some_and(|i| i.badge.is_none()) => rsx! {
                        section { class: "card",
                            div { class: "card-header",
                                h2 { "Choose your subdomain" }
                                span { class: "badge warn", "Badge needed" }
                            }
                            p { style: "margin-top: 0", "A subdomain needs a verified badge on your Viso persona: GitHub, Google or a Freenet ghostkey. Get one in Viso, then reload this page. You can claim accounts the bridge made for you below without one." }
                        }
                    },
                    (None, None) => rsx! { ClaimSubdomain { domain: domain.clone(), busy, on_send: send } },
                    (Some(sub), _) => rsx! {
                        section { class: "card",
                            div { class: "card-header",
                                div { class: "title",
                                    h2 { "{sub}.{domain}" }
                                    span { class: "badge ok", "Your subdomain" }
                                }
                                a { class: "button", href: "https://{sub}.{domain}/", target: "_blank", "Public page" }
                            }
                            p { class: "muted", style: "margin-top: 0", "Your subdomain is permanent and cannot be changed." }
                            Wizard { busy, processing: creating.clone(), portal, on_send: send }
                        }
                    },
                }
                for a in state.accounts.clone() {
                    AccountCard { key: "{a.handle}", processing: on_account(&a.handle), account: a, busy, portal, identity, on_send: send }
                }
                ClaimAuthor { busy, processing: claiming.clone(), on_send: send }
                }
                Devices {
                    devices: state.devices.clone(),
                    me: identity().map(|i| fedlink_core::key_to_string(&i.app().verifying_key())).unwrap_or_default(),
                    busy,
                    portal,
                    phase,
                    on_send: send,
                }
                if !requests().is_empty() {
                    section { class: "card",
                        div { class: "card-header", h2 { "Your requests" } }
                        ul { class: "list",
                            for (id, r, o) in requests() {
                                li { key: "{id}",
                                    span { {describe(&r)} }
                                    OutcomeBadge { outcome: o.clone() }
                                    if let (Request::ClaimAuthor { handle }, Some(Outcome::AwaitingProof { text })) = (&r, &o) {
                                        ProofBox { handle: handle.clone(), text: text.clone() }
                                    }
                                    if let Some(Outcome::Moderated { .. }) = &o {
                                        AppealBox { request: id.clone(), busy, on_send: send }
                                    }
                                }
                            }
                        }
                    }
                }
                SignOut { portal, phase }
            }
        }
    };

    rsx! {
        document::Style { {brand::CSS} }
        document::Link { rel: "icon", href: favicon }
        header { class: "topbar",
            span { class: "logo", aria_hidden: "true", dangerous_inner_html: brand::LOGO_SVG }
            span { class: "product", "fedlink" }
            span { class: "context", "Portal" }
            span { class: "spacer" }
            span { class: "who", "{domain}" }
        }
        main { class: "page",
            if brand::is_dev_domain(&domain) {
                div { class: "dev-warning", role: "alert",
                    span { class: "icon", aria_hidden: "true", "!" }
                    div { strong { {brand::DEV_WARNING_TITLE} } {brand::DEV_WARNING} }
                }
            }
            div { class: "hero",
                h1 { {brand::HEADLINE} }
                p { {brand::TAGLINE} }
                if let Some(c) = config() {
                    p { class: "muted",
                        if c.approvals { "New subdomains and accounts are approved by the bridge's admin." } else { "Requests are carried out at once." }
                    }
                }
            }
            if let Some(n) = notice() {
                p { class: "alert", role: "alert", "{n}" }
            }
            {body}
        }
    }
}

/// What is under way for an element, as "Processing: …".
fn action(r: &Request) -> String {
    match r {
        Request::ClaimSubdomain { name } => format!("subdomain {name}"),
        Request::CreateAccount { name, .. } => format!("creating account {name}"),
        Request::UpdateProfile { .. } => "saving the profile".into(),
        Request::DeleteAccount { .. } => "deleting the account".into(),
        Request::ClaimAuthor { handle } => format!("claiming {handle}"),
        Request::ClaimOwnAuthor => "claiming your mirrored accounts".into(),
        Request::NameDevice { name } => format!("naming this device {name}"),
        Request::UnlinkDevice { .. } => "unlinking a device".into(),
        Request::Appeal { .. } => "sending an appeal".into(),
        Request::SetAliases { .. } => "saving the aliases".into(),
    }
}

/// Shown above an element while a request for it is under way.
#[component]
fn Processing(action: String) -> Element {
    rsx! {
        div { class: "processing", role: "status",
            Spinner {}
            "Processing: {action}…"
        }
    }
}

fn describe(r: &Request) -> String {
    match r {
        Request::ClaimSubdomain { name } => format!("Subdomain {name}"),
        Request::CreateAccount { name, .. } => format!("New account {name}"),
        Request::UpdateProfile { handle, .. } => format!("Profile of {handle}"),
        Request::DeleteAccount { handle } => format!("Delete {handle}"),
        Request::ClaimAuthor { handle } => format!("Claim {handle}"),
        Request::ClaimOwnAuthor => "Claim your mirrored accounts".into(),
        Request::NameDevice { name } => format!("Device name {name}"),
        Request::UnlinkDevice { app_key } => {
            format!("Unlink device {}…", &app_key[..8.min(app_key.len())])
        }
        Request::Appeal { .. } => "Appeal".into(),
        Request::SetAliases { handle, .. } => format!("Aliases of {handle}"),
    }
}

#[component]
fn OutcomeBadge(outcome: Option<Outcome>) -> Element {
    match outcome {
        None => rsx! { span { class: "badge info", Spinner {} "Sent, waiting for the bridge" } },
        Some(Outcome::Pending) => {
            rsx! { span { class: "badge warn", Spinner {} "Waiting for the admin" } }
        }
        Some(Outcome::Moderated { reason }) => rsx! {
            span { class: "badge err", title: "{reason}", "Declined by automatic moderation: {reason}" }
        },
        Some(Outcome::Appealed { by_system, .. }) => rsx! {
            span { class: "badge warn", Spinner {}
                if by_system { "Waiting for the admin (moderation gave no answer)" } else { "Appeal waiting for the admin" }
            }
        },
        Some(Outcome::AwaitingProof { .. }) => {
            rsx! { span { class: "badge warn", Spinner {} "Waiting for your proof post" } }
        }
        Some(Outcome::Done { detail }) => {
            rsx! { span { class: "badge ok", title: "{detail}", "Done: {detail}" } }
        }
        Some(Outcome::Rejected { reason }) => {
            rsx! { span { class: "badge err", title: "{reason}", "Rejected: {reason}" } }
        }
        Some(Outcome::Failed { error }) => {
            rsx! { span { class: "badge err", title: "{error}", "Failed: {error}" } }
        }
    }
}

/// What an account on a user subdomain posts.
#[derive(Clone, Copy, PartialEq)]
enum SourceKind {
    Portal,
    Website,
    Outbox,
    Both,
    Contract,
}

impl SourceKind {
    const ALL: [SourceKind; 5] = [
        Self::Portal,
        Self::Website,
        Self::Outbox,
        Self::Both,
        Self::Contract,
    ];

    fn of(a: &OwnedAccount) -> Self {
        if a.portal {
            return Self::Portal;
        }
        match (&a.contract, &a.site, &a.owner_key) {
            (Some(_), ..) => Self::Contract,
            (None, Some(_), Some(_)) => Self::Both,
            (None, None, Some(_)) => Self::Outbox,
            _ => Self::Website,
        }
    }

    fn website(self) -> bool {
        matches!(self, Self::Website | Self::Both)
    }

    fn outbox(self) -> bool {
        matches!(self, Self::Outbox | Self::Both)
    }

    fn value(self) -> &'static str {
        match self {
            Self::Portal => "portal",
            Self::Website => "website",
            Self::Outbox => "outbox",
            Self::Both => "both",
            Self::Contract => "contract",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Portal => "Posts I write here",
            Self::Website => "A Freenet website's feed",
            Self::Outbox => "An owner outbox",
            Self::Both => "A website's feed and an owner outbox",
            Self::Contract => "A contract of mine (feed, album, website)",
        }
    }

    /// What the option is, and how to use it.
    fn explain(self) -> &'static str {
        match self {
            Self::Portal => {
                "Write posts right here in the portal, from any of your signed-in devices; nothing else to set up. Each device signs what it writes with its own sign-in, and unlinking a device stops its posts."
            }
            Self::Website => {
                "Your Freenet website already has an RSS, Atom or JSON feed. The bridge reads it and posts each new entry; edited entries are updated. Give the website's contract id and the feed's path inside it. Nothing else changes on your site."
            }
            Self::Outbox => {
                "You write posts (and follows, unfollows, deletes) yourself, signed with your owner key: with the fedlink command line tool, or from your site with the fedlink compose widget. Give the owner public key; the bridge posts what lands in its outbox."
            }
            Self::Both => {
                "A website's feed plus an owner outbox on the same account: feed entries go out automatically, and you can post, follow and delete on top of them."
            }
            Self::Contract => {
                "Something of yours that already lives on Freenet: a Freebird feed, a Pixie album, or a website. The bridge reads its posts directly, no feed file needed. Give its contract id; only single-author contracts can be linked here. Radica personas are mirrored already: claim yours instead."
            }
        }
    }
}

/// Writing posts for an account that posts what is written here: this
/// device's outbox for it, and its posts so far.
#[component]
fn Compose(
    name: String,
    portal: Signal<Option<Rc<Portal>>>,
    identity: Signal<Option<Identity>>,
) -> Element {
    let mut text = use_signal(String::new);
    let mut writing = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    // Bumped to reload the list after a write.
    let mut written = use_signal(|| 0u32);
    let account = name.clone();
    let posts = use_resource(move || {
        let account = account.clone();
        let _ = written();
        async move {
            match (portal(), identity()) {
                (Some(p), Some(id)) => p.my_posts(&id, &account).await,
                _ => Ok(Vec::new()),
            }
        }
    });
    let write = move |command: fedlink_core::Command| {
        let name = name.clone();
        async move {
            let (Some(p), Some(id)) = (portal(), identity()) else {
                return;
            };
            writing.set(true);
            match p.write(&id, &name, command).await {
                Ok(()) => {
                    error.set(None);
                    text.set(String::new());
                }
                Err(e) => error.set(Some(e)),
            }
            writing.set(false);
            written += 1;
        }
    };
    let post = write.clone();
    rsx! {
        h3 { "Write a post" }
        textarea {
            rows: 3,
            value: "{text}",
            placeholder: "What's new? (plain text)",
            oninput: move |e| text.set(e.value()),
        }
        if let Some(e) = error() {
            p { class: "alert", role: "alert", style: "margin-top: .6rem", "{e}" }
        }
        div { class: "actions", style: "margin-top: .6rem",
            button {
                class: "primary",
                disabled: writing() || text().trim().is_empty(),
                onclick: move |_| {
                    let body = text().trim().to_owned();
                    let content = format!("<p>{}</p>", fedlink_core::portal::escape_text(&body));
                    post(fedlink_core::Command::Post { content, in_reply_to: None })
                },
                if writing() { Spinner {} }
                "Post"
            }
            span { class: "muted", "The bridge picks it up within a minute." }
        }
        match &*posts.read() {
            Some(Ok(list)) if !list.is_empty() => rsx! {
                details {
                    summary { "{list.len()} posts written on this device" }
                    ul { class: "list",
                        for (id, content) in list.clone() {
                            li { key: "{id}",
                                span { dangerous_inner_html: "{content}" }
                                button {
                                    class: "danger",
                                    disabled: writing(),
                                    onclick: {
                                        let write = write.clone();
                                        move |_| write(fedlink_core::Command::Delete { post: id.clone() })
                                    },
                                    "Delete"
                                }
                            }
                        }
                    }
                }
            },
            Some(Err(e)) => rsx! { p { class: "muted", "Your posts: {e}" } },
            _ => rsx! {},
        }
    }
}

/// The persona's devices, each of which can be unlinked.
#[component]
fn Devices(
    devices: Vec<fedlink_core::portal::Device>,
    me: String,
    busy: bool,
    portal: Signal<Option<Rc<Portal>>>,
    phase: Signal<Phase>,
    on_send: EventHandler<Request>,
) -> Element {
    let mut confirm = use_signal(|| None::<String>);
    let mut renaming = use_signal(|| None::<String>);
    if devices.is_empty() {
        return rsx! {};
    }
    rsx! {
        section { class: "card",
            div { class: "card-header", h2 { "Devices" } }
            p { class: "muted", style: "margin-top: 0", "Every sign-in is a device. An unlinked device can no longer make requests or post." }
            ul { class: "list",
                for d in devices {
                    li { key: "{d.app_key}",
                        span {
                            strong { {d.name.clone().unwrap_or_else(|| "Unnamed device".into())} }
                            if d.app_key == me { span { class: "badge info", style: "margin-left: .5rem", "This device" } }
                            br {}
                            code { {format!("{}…", &d.app_key[..12.min(d.app_key.len())])} }
                            // Only this device can name itself.
                            if d.app_key == me {
                                if let Some(name) = renaming() {
                                    span { class: "actions", style: "margin-top: .4rem",
                                        input { r#type: "text", value: "{name}", oninput: move |e| renaming.set(Some(e.value())) }
                                        button {
                                            class: "primary",
                                            disabled: busy || name.trim().is_empty(),
                                            onclick: move |_| {
                                                if let Some(n) = renaming() {
                                                    on_send.call(Request::NameDevice { name: n.trim().to_owned() });
                                                }
                                                renaming.set(None);
                                            },
                                            "Save"
                                        }
                                        button { onclick: move |_| renaming.set(None), "Cancel" }
                                    }
                                } else {
                                    button {
                                        style: "margin-left: .5rem",
                                        onclick: {
                                            let current = d.name.clone().unwrap_or_default();
                                            move |_| renaming.set(Some(current.clone()))
                                        },
                                        if d.name.is_some() { "Rename" } else { "Name it" }
                                    }
                                }
                            }
                        }
                        if confirm() == Some(d.app_key.clone()) {
                            span { class: "actions",
                                button {
                                    class: "danger",
                                    disabled: busy,
                                    onclick: {
                                        let key = d.app_key.clone();
                                        let me = me.clone();
                                        move |_| {
                                            let key = key.clone();
                                            let me = me.clone();
                                            on_send.call(Request::UnlinkDevice { app_key: key.clone() });
                                            confirm.set(None);
                                            // Unlinking this device signs it out here too.
                                            if key == me {
                                                spawn(async move {
                                                    if let Some(p) = portal() {
                                                        let _ = p.sign_out().await;
                                                    }
                                                    phase.set(Phase::SignedOut);
                                                });
                                            }
                                        }
                                    },
                                    if d.app_key == me { "Unlink and sign out" } else { "Really unlink" }
                                }
                                button { onclick: move |_| confirm.set(None), "Keep" }
                            }
                        } else {
                            button {
                                class: "danger",
                                onclick: {
                                    let key = d.app_key.clone();
                                    move |_| confirm.set(Some(key.clone()))
                                },
                                "Unlink"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Appealing a request automatic moderation declined: why it is fine.
#[component]
fn AppealBox(request: String, busy: bool, on_send: EventHandler<Request>) -> Element {
    let mut text = use_signal(String::new);
    let mut open = use_signal(|| false);
    rsx! {
        div { class: "proof",
            if open() {
                label { "Why is it fine? The bridge's admin reads this."
                    textarea { rows: 2, value: "{text}", oninput: move |e| text.set(e.value()) }
                }
                div { class: "actions", style: "margin-top: .5rem",
                    button {
                        class: "primary",
                        disabled: busy || text().trim().is_empty(),
                        onclick: move |_| {
                            on_send.call(Request::Appeal { request: request.clone(), text: text().trim().to_owned() });
                            open.set(false);
                        },
                        if busy { Spinner {} }
                        "Send appeal"
                    }
                    button { onclick: move |_| open.set(false), "Cancel" }
                }
            } else {
                button { onclick: move |_| open.set(true), "Appeal to the admin" }
            }
        }
    }
}

/// What to post to prove a claim.
#[component]
fn ProofBox(handle: String, text: String) -> Element {
    rsx! {
        div { class: "proof",
            p { style: "margin: 0 0 .4rem",
                "Prove that " strong { "{handle}" } " is yours: post this text from that account, exactly as shown."
            }
            code { class: "proof-text", "{text}" }
            p { class: "muted", style: "margin: .4rem 0 0",
                "The bridge looks for it in the account's contract every 5 minutes. You can delete the post once the claim is done. Without it the claim ends after 7 days."
            }
        }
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

/// The submit button of a request form.
#[component]
fn Submit(busy: bool, label: &'static str, primary: bool) -> Element {
    rsx! {
        button { class: if primary { "primary" } else { "" }, r#type: "submit", disabled: busy,
            if busy { Spinner {} }
            "{label}"
        }
    }
}

#[component]
fn ClaimSubdomain(domain: String, busy: bool, on_send: EventHandler<Request>) -> Element {
    let mut name = use_signal(String::new);
    let reserved = move || fedlink_core::reserved_subdomain(name().trim());
    rsx! {
        form { class: "card",
            onsubmit: move |e: FormEvent| {
                e.prevent_default();
                if !reserved() {
                    on_send.call(Request::ClaimSubdomain { name: name().trim().to_owned() });
                }
            },
            div { class: "card-header", h2 { "Choose your subdomain" } }
            label { "Subdomain"
                span { class: "hint", "a-z, 0-9 and _. Your accounts will be @name@" strong { "{name}.{domain}" } }
                span { class: "hint", strong { "Subdomains are permanent and cannot be changed." } }
                input { r#type: "text", value: "{name}", oninput: move |e| name.set(e.value()) }
            }
            if reserved() { p { class: "error", "{name().trim()}.{domain} is kept for the bridge itself: pick another." } }
            div { class: "actions", Submit { busy, label: "Request subdomain", primary: true } }
        }
    }
}

/// Making an account, step by step: its name, what it posts, the details
/// (tested before going on), and a last look. What it posts is fixed then.
#[component]
fn Wizard(
    busy: bool,
    processing: Option<String>,
    portal: Signal<Option<Rc<Portal>>>,
    on_send: EventHandler<Request>,
) -> Element {
    let mut step = use_signal(|| 1u8);
    let mut name = use_signal(String::new);
    let mut display = use_signal(String::new);
    let mut kind = use_signal(|| SourceKind::Portal);
    let mut site = use_signal(String::new);
    let mut feed = use_signal(String::new);
    let mut owner = use_signal(String::new);
    let mut contract = use_signal(String::new);
    // Only the chosen kind's fields count.
    let chosen = move || {
        let k = kind();
        SourceSpec {
            site: opt(site()).filter(|_| k.website()),
            feed_path: opt(feed()).filter(|_| k.website()),
            owner_key: opt(owner()).filter(|_| k.outbox()),
            contract: opt(contract()).filter(|_| k == SourceKind::Contract),
            portal: k == SourceKind::Portal,
        }
    };
    let mut tested = use_signal(|| None::<(SourceSpec, Result<Vec<String>, String>)>);
    let mut testing = use_signal(|| false);
    // Going on needs a passing test of exactly what is filled in now.
    let passed = move || {
        tested
            .read()
            .as_ref()
            .is_some_and(|(s, r)| *s == chosen() && r.is_ok())
    };
    let name_ok = move || fedlink_core::valid_account(name().trim());
    let steps = ["Name", "What it posts", "Details and test", "Create"];
    rsx! {
        if let Some(a) = processing.clone() { Processing { action: a } }
        fieldset { class: "plain", disabled: processing.is_some(),
        h3 { "New account" }
        ol { class: "steps",
            for (i, label) in steps.iter().enumerate() {
                li { class: if step() as usize == i + 1 { "current" } else if (step() as usize) > i + 1 { "done" } else { "" },
                    "{label}"
                }
            }
        }
        match step() {
            1 => rsx! {
                div { class: "form-grid",
                    label { "Account name"
                        span { class: "hint", "a-z, 0-9 and _; fixed once made" }
                        input { r#type: "text", value: "{name}", oninput: move |e| name.set(e.value()) }
                    }
                    label { "Display name"
                        span { class: "hint", "Shown on its profile; can change later" }
                        input { r#type: "text", value: "{display}", oninput: move |e| display.set(e.value()) }
                    }
                }
                div { class: "actions", style: "margin-top: 1rem",
                    button { class: "primary", disabled: !name_ok(), onclick: move |_| step.set(2), "Next" }
                }
            },
            2 => rsx! {
                fieldset { class: "choices",
                    legend { "What this account posts (fixed once the account is made)" }
                    for k in SourceKind::ALL {
                        label { class: "check",
                            input {
                                r#type: "radio",
                                name: "wizard-kind",
                                value: k.value(),
                                checked: kind() == k,
                                onchange: move |_| kind.set(k),
                            }
                            span {
                                strong { {k.label()} }
                                span { class: "hint", {k.explain()} }
                            }
                        }
                    }
                }
                div { class: "actions", style: "margin-top: 1rem",
                    button { onclick: move |_| step.set(1), "Back" }
                    button { class: "primary", onclick: move |_| step.set(3), "Next" }
                }
            },
            3 => rsx! {
                p { class: "muted", style: "margin: 0", strong { {kind().label()} } " · " {kind().explain()} }
                if kind().website() {
                    div { class: "form-grid",
                        label { "Freenet website" span { class: "hint", "Contract instance id" }
                            input { r#type: "text", value: "{site}", oninput: move |e| site.set(e.value()) }
                        }
                        label { "Feed path" span { class: "hint", "RSS, Atom or JSON Feed inside the website" }
                            input { r#type: "text", value: "{feed}", placeholder: "feed.xml", oninput: move |e| feed.set(e.value()) }
                        }
                    }
                }
                if kind().outbox() {
                    label { "Owner public key" span { class: "hint", "Its outbox: posts, follows, deletes" }
                        input { r#type: "text", value: "{owner}", oninput: move |e| owner.set(e.value()) }
                    }
                }
                if kind() == SourceKind::Contract {
                    label { "Contract of yours"
                        span { class: "hint", "A Freebird feed, a Pixie album, a website" }
                        input { r#type: "text", value: "{contract}", oninput: move |e| contract.set(e.value()) }
                    }
                }
                if let Some((s, result)) = tested() {
                    if s == chosen() {
                        match result {
                            Ok(lines) => rsx! {
                                div { class: "test ok", role: "status",
                                    strong { "Test passed" }
                                    ul { for l in lines { li { "{l}" } } }
                                }
                            },
                            Err(e) => rsx! {
                                div { class: "test err", role: "alert", strong { "Test failed: " } "{e}" }
                            },
                        }
                    }
                }
                div { class: "actions", style: "margin-top: 1rem",
                    button { onclick: move |_| step.set(2), "Back" }
                    button {
                        disabled: testing(),
                        onclick: move |_| async move {
                            let Some(p) = portal() else { return };
                            testing.set(true);
                            let s = chosen();
                            let result = p.test_sources(&s).await;
                            tested.set(Some((s, result)));
                            testing.set(false);
                        },
                        if testing() { Spinner {} }
                        "Test"
                    }
                    button { class: "primary", disabled: !passed(), onclick: move |_| step.set(4), "Next" }
                    if !passed() {
                        span { class: "muted", "Going on needs a passing test." }
                    }
                }
            },
            _ => rsx! {
                dl { class: "meta",
                    dt { "Account" } dd { strong { {name().trim().to_owned()} } }
                    if let Some(d) = opt(display()) { dt { "Display name" } dd { "{d}" } }
                    dt { "Posts" } dd { {kind().label()} }
                    if let Some(v) = chosen().site { dt { "Website" } dd { code { "{v}" } } }
                    if let Some(v) = chosen().feed_path { dt { "Feed" } dd { code { "{v}" } } }
                    if let Some(v) = chosen().owner_key { dt { "Owner key" } dd { code { "{v}" } } }
                    if let Some(v) = chosen().contract { dt { "Contract" } dd { code { "{v}" } } }
                }
                p { class: "muted", "What the account posts cannot be changed later: only its name on profiles and its profile text. To post from something else, delete it and make a new one." }
                div { class: "actions", style: "margin-top: 1rem",
                    button { onclick: move |_| step.set(3), "Back" }
                    button {
                        class: "primary",
                        disabled: busy || !passed(),
                        onclick: move |_| {
                            on_send.call(Request::CreateAccount {
                                name: name().trim().to_owned(),
                                display_name: opt(display()),
                                summary: None,
                                sources: chosen(),
                            });
                            step.set(1);
                            name.set(String::new());
                            display.set(String::new());
                            tested.set(None);
                        },
                        if busy { Spinner {} }
                        "Create account"
                    }
                }
            },
        }
        }
    }
}

#[component]
fn ClaimAuthor(busy: bool, processing: Option<String>, on_send: EventHandler<Request>) -> Element {
    let mut handle = use_signal(String::new);
    rsx! {
        form { class: "card",
            onsubmit: move |e: FormEvent| {
                e.prevent_default();
                on_send.call(Request::ClaimAuthor { handle: handle().trim().to_owned() });
            },
            div { class: "card-header", h2 { "Claim an author account" } }
            if let Some(a) = processing.clone() { Processing { action: a } }
            fieldset { class: "plain", disabled: processing.is_some(),
            label { "Handle"
                span { class: "hint", "An account the bridge made for you from a River room, a board or a directory. If its key is your persona's, it is yours at once; otherwise you get a text to post from it." }
                input { r#type: "text", value: "{handle}", placeholder: "@you@room.bridge.example", oninput: move |e| handle.set(e.value()) }
            }
            div { class: "actions", Submit { busy, label: "Claim", primary: false } }
            }
        }
    }
}

#[component]
fn AccountCard(
    account: OwnedAccount,
    busy: bool,
    processing: Option<String>,
    portal: Signal<Option<Rc<Portal>>>,
    identity: Signal<Option<Identity>>,
    on_send: EventHandler<Request>,
) -> Element {
    let a = account.clone();
    let mut display = use_signal(|| a.display_name.clone().unwrap_or_default());
    let mut summary = use_signal(|| a.summary.clone().unwrap_or_default());
    let mut enabled = use_signal(|| a.enabled);
    let mut confirm = use_signal(|| false);
    let mut aliases = use_signal(|| a.also_known_as.join("\n"));
    let handle = a.handle.clone();
    let (h1, h2, h3) = (handle.clone(), handle.clone(), handle.clone());
    rsx! {
        section { class: "card",
            if let Some(a) = processing.clone() { Processing { action: a } }
            fieldset { class: "plain", disabled: processing.is_some(),
            div { class: "card-header",
                div { class: "title",
                    h2 { "{a.handle}" }
                    if a.claimed {
                        span { class: "badge info", "Claimed" }
                    } else if a.enabled {
                        span { class: "badge ok", "Enabled" }
                    } else {
                        span { class: "badge neutral", "Disabled" }
                    }
                    if let Some(k) = &a.kind { span { class: "badge info", "{k}" } }
                }
            }
            div { class: "stats",
                div { class: "stat", span { class: "n", "{a.posts}" } span { class: "l", "Posts" } }
                div { class: "stat", span { class: "n", "{a.followers}" } span { class: "l", "Followers" } }
            }
            if let Some(e) = &a.error {
                p { class: "muted", "Last sync: {e}" }
            }
            if !a.following.is_empty() {
                h3 { "Following" }
                ul { class: "list",
                    for f in a.following.iter() {
                        li { key: "{f.actor}",
                            a { href: "{f.actor}", rel: "nofollow noopener", target: "_blank",
                                {f.handle.clone().unwrap_or_else(|| f.actor.clone())}
                            }
                            if !f.accepted { span { class: "muted", " (waiting for their server)" } }
                        }
                    }
                }
            }
            if a.portal && !a.claimed {
                Compose { name: a.name.clone(), portal, identity }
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
                h3 { "Profile" }
                label { "Display name" input { r#type: "text", value: "{display}", oninput: move |e| display.set(e.value()) } }
                label { "Profile text" span { class: "hint", "HTML" } textarea { rows: 2, value: "{summary}", oninput: move |e| summary.set(e.value()) } }
                if !a.claimed {
                    label { class: "check", input { r#type: "checkbox", checked: enabled(), onchange: move |e| enabled.set(e.checked()) } "Enabled" }
                }
                div { class: "actions", Submit { busy, label: "Save profile", primary: false } }
            }
            form {
                onsubmit: move |e: FormEvent| {
                    e.prevent_default();
                    on_send.call(Request::SetAliases {
                        handle: h2.clone(),
                        aliases: aliases().lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect(),
                    });
                },
                h3 { "Moving here from another account" }
                label { "Also known as"
                    span { class: "hint", "one per line: user@host or the account's URL" }
                    textarea { rows: 2, value: "{aliases}", placeholder: "you@mastodon.social", oninput: move |e| aliases.set(e.value()) }
                }
                p { class: "muted", "Name your old account here and save, then start the move on the old account (in Mastodon: Preferences → Account → Move to a different account) with {a.handle}. Its followers then follow this account. Keep the alias afterwards." }
                div { class: "actions", Submit { busy, label: "Save aliases", primary: false } }
            }
            if !a.claimed {
                h3 { "Posts from" }
                dl { class: "meta",
                    dt { "Kind" } dd { {SourceKind::of(&a).label()} }
                    if let Some(v) = &a.site { dt { "Website" } dd { code { "{v}" } } }
                    if let Some(v) = &a.feed_path { dt { "Feed" } dd { code { "{v}" } } }
                    if let Some(v) = &a.owner_key { dt { "Owner key" } dd { code { "{v}" } } }
                    if let Some(v) = &a.contract { dt { "Contract" } dd { code { "{v}" } } }
                }
                p { class: "muted", "Fixed: to post from something else, delete this account and make a new one." }
            }
            div { class: "actions", style: "margin-top: 1.25rem",
                if confirm() {
                    button { class: "danger", disabled: busy, onclick: move |_| on_send.call(Request::DeleteAccount { handle: h3.clone() }),
                        if busy { Spinner {} }
                        if a.claimed { "Really release it" } else { "Really delete it" }
                    }
                    button { onclick: move |_| confirm.set(false), "Keep" }
                } else {
                    button { class: "danger", onclick: move |_| confirm.set(true), if a.claimed { "Release" } else { "Delete account" } }
                }
            }
            }
        }
    }
}
