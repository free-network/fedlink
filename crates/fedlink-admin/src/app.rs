use dioxus::prelude::*;
use fedlink_core::admin::{
    Decision, PortalSettings, PortalStatus, SourceConfig, SourceStatus, Status,
};
use fedlink_core::portal::Request as PortalRequestKind;
use gloo_net::http::{Request, Response};

const CSS: &str = r#"
body { font-family: system-ui, sans-serif; margin: 0; background: #f6f6f4; color: #1d1d1b; }
main { max-width: 64rem; margin: 0 auto; padding: 1.5rem; }
.brand { display: flex; align-items: center; gap: .6rem; }
.logo { width: 40px; height: 40px; flex: none; display: inline-block; }
.logo svg { width: 100%; height: 100%; display: block; }
header { display: flex; justify-content: space-between; align-items: baseline; gap: 1rem; flex-wrap: wrap; }
h1 { font-size: 1.4rem; margin: 0; }
code { font-size: .85em; background: #ecebe6; padding: .1em .3em; border-radius: 3px; word-break: break-all; }
pre { background: #ecebe6; padding: .6rem; border-radius: 4px; white-space: pre-wrap; word-break: break-all; font-size: .8rem; }
.card { background: #fff; border: 1px solid #deddd6; border-radius: 6px; padding: 1rem; margin: 1rem 0; }
.row { display: flex; justify-content: space-between; align-items: baseline; gap: 1rem; flex-wrap: wrap; }
.muted { color: #6b6a63; font-size: .9rem; }
.error { color: #a4161a; }
.stats span { margin-right: 1rem; }
.accounts { margin: .3rem 0 0; padding-left: 1.2rem; }
.pending { margin: .3rem 0; }
button { font: inherit; padding: .35rem .8rem; border: 1px solid #b9b8af; border-radius: 4px; background: #fff; cursor: pointer; }
button.primary { background: #2b4c7e; border-color: #2b4c7e; color: #fff; }
button.danger { color: #a4161a; }
form label { display: block; margin: .6rem 0; }
form input[type=text], form textarea, form select { display: block; width: 100%; box-sizing: border-box; font: inherit; padding: .35rem; }
.actions { display: flex; gap: .5rem; margin-top: .8rem; }
"#;

/// An error body from the API, or a transport failure.
async fn check(resp: Result<Response, gloo_net::Error>) -> Result<Response, String> {
    let resp = resp.map_err(|e| e.to_string())?;
    if resp.ok() {
        Ok(resp)
    } else {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Err(if text.is_empty() {
            format!("HTTP {status}")
        } else {
            text
        })
    }
}

async fn load() -> Result<Status, String> {
    check(Request::get("/api/status").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

async fn save(config: SourceConfig, new: bool) -> Result<(), String> {
    let req = if new {
        Request::post("/api/sources")
    } else {
        Request::put(&format!("/api/sources/{}", config.name))
    };
    check(req.json(&config).map_err(|e| e.to_string())?.send().await)
        .await
        .map(drop)
}

async fn remove(name: String) -> Result<(), String> {
    check(
        Request::delete(&format!("/api/sources/{name}"))
            .send()
            .await,
    )
    .await
    .map(drop)
}

async fn set_auto_approve(auto_approve: bool) -> Result<(), String> {
    let req = Request::put("/api/portal/settings").json(&PortalSettings { auto_approve });
    check(req.map_err(|e| e.to_string())?.send().await)
        .await
        .map(drop)
}

async fn decide(app_key: String, id: String, approve: bool) -> Result<(), String> {
    let req = Request::post(&format!("/api/portal/requests/{app_key}/{id}")).json(&Decision {
        approve,
        reason: None,
    });
    check(req.map_err(|e| e.to_string())?.send().await)
        .await
        .map(drop)
}

async fn sync_now() -> Result<(), String> {
    check(Request::post("/api/sync").send().await)
        .await
        .map(drop)
}

/// The form being edited, if any, and whether it is a new source.
#[derive(Clone, PartialEq)]
struct Editing {
    config: SourceConfig,
    new: bool,
}

#[component]
pub fn App() -> Element {
    let mut status = use_resource(load);
    let mut editing = use_signal(|| None::<Editing>);
    let mut notice = use_signal(|| None::<String>);

    let content = match &*status.read() {
        None => rsx! { p { class: "muted", "Loading…" } },
        Some(Err(e)) => rsx! { p { class: "error", "Cannot reach the bridge: {e}" } },
        Some(Ok(s)) => {
            let s = s.clone();
            rsx! {
                header {
                    h1 { class: "brand",
                        span { class: "logo", aria_hidden: "true", dangerous_inner_html: fedlink_core::brand::LOGO_SVG }
                        "fedlink bridge · {s.domain}"
                    }
                    div { class: "actions",
                        button {
                            onclick: move |_| async move {
                                notice.set(sync_now().await.err());
                                status.restart();
                            },
                            "Sync now"
                        }
                        button {
                            class: "primary",
                            onclick: move |_| editing.set(Some(Editing {
                                config: SourceConfig { enabled: true, ..Default::default() },
                                new: true,
                            })),
                            "Add source"
                        }
                    }
                }
                p { class: "muted", "Inbox key: " code { "{s.bridge_key}" } }
                if let Some(n) = notice() {
                    p { class: "error", "{n}" }
                }
                if let Some(e) = editing() {
                    SourceForm {
                        editing: e,
                        kinds: s.kinds.clone(),
                        on_done: move |saved: bool| {
                            editing.set(None);
                            if saved {
                                status.restart();
                            }
                        },
                    }
                }
                if let Some(portal) = s.portal.clone() {
                    PortalCard {
                        portal,
                        on_change: move |result: Result<(), String>| {
                            notice.set(result.err());
                            status.restart();
                        },
                    }
                }
                if s.sources.is_empty() {
                    p { class: "muted", "No sources yet. Add a Freenet site with a feed, an owner outbox, or any contract to extract." }
                }
                for source in s.sources.clone() {
                    SourceCard {
                        key: "{source.config.name}",
                        bridge_key: s.bridge_key.clone(),
                        source: source.clone(),
                        on_edit: move |config: SourceConfig| editing.set(Some(Editing { config, new: false })),
                        on_delete: move |name: String| async move {
                            notice.set(remove(name).await.err());
                            status.restart();
                        },
                    }
                }
            }
        }
    };

    rsx! {
        document::Style { {CSS} }
        document::Link { rel: "icon", href: fedlink_core::brand::favicon() }
        main { {content} }
    }
}

#[component]
fn SourceCard(
    bridge_key: String,
    source: SourceStatus,
    on_edit: EventHandler<SourceConfig>,
    on_delete: EventHandler<String>,
) -> Element {
    let mut confirm = use_signal(|| false);
    let mut show_embed = use_signal(|| false);
    let c = source.config.clone();
    let last_sync = source.last_sync.map(ago).unwrap_or_else(|| "never".into());
    // An extracted contract's replies land in its accounts' inboxes; the group's is shown.
    let account = if c.contract.is_some() {
        format!("{0}.{0}", c.name)
    } else {
        c.name.clone()
    };
    let embed = format!(
        "<div class=\"fedlink\" data-bridge=\"{bridge_key}\" data-account=\"{account}\"></div>\n\
         <script type=\"module\">import init from \"./fedlink/fedlink_site.js\"; init();</script>"
    );
    rsx! {
        div { class: "card",
            div { class: "row",
                div {
                    strong { "{source.handle}" }
                    if let Some(d) = &c.display_name {
                        span { class: "muted", " · {d}" }
                    }
                    if !c.enabled {
                        span { class: "muted", " · disabled" }
                    }
                }
                span { class: "muted", "synced {last_sync}" }
            }
            if let Some(e) = &source.last_error {
                p { class: "error", "{e}" }
            }
            p { class: "stats muted",
                span { "{source.posts} posts" }
                span { "{source.followers} followers" }
                span { "{source.following} following" }
                span { "{source.inbox} in inbox" }
            }
            if let Some(site) = &c.site {
                p { class: "muted", "Site " code { "{site}" } " · feed " code { {c.feed_path.clone().unwrap_or_default()} } }
            }
            if let Some(owner) = &c.owner_key {
                p { class: "muted", "Owner outbox " code { "{owner}" } }
            }
            if let Some(contract) = &c.contract {
                p { class: "muted",
                    "Extracted contract " code { "{contract}" } " · "
                    {source.kind.clone().unwrap_or_else(|| "kind not known yet".into())}
                    if c.kind.is_none() && source.kind.is_some() { " (detected)" }
                }
                if source.accounts.len() > 1 {
                    details {
                        summary { class: "muted", "{source.accounts.len() - 1} author accounts" }
                        ul { class: "accounts",
                            for a in source.accounts.iter().filter(|a| a.author.is_some()) {
                                li {
                                    strong { "{a.handle}" }
                                    if let Some(d) = &a.display_name { span { class: "muted", " · {d}" } }
                                    span { class: "muted", " · {a.posts} posts · {a.followers} followers" }
                                }
                            }
                        }
                    }
                }
            }
            p { class: "muted", "Inbox shard " code { "{source.inbox_id}" } }
            if show_embed() {
                p { class: "muted", "Show replies on the site: copy the widget files to " code { "fedlink/" } " and add" }
                pre { "{embed}" }
            }
            div { class: "actions",
                button { onclick: move |_| on_edit.call(c.clone()), "Edit" }
                button { onclick: move |_| show_embed.toggle(), if show_embed() { "Hide widget" } else { "Widget" } }
                if confirm() {
                    button {
                        class: "danger",
                        onclick: {
                            let name = source.config.name.clone();
                            move |_| on_delete.call(name.clone())
                        },
                        "Really delete {source.handle}"
                    }
                    button { onclick: move |_| confirm.set(false), "Keep" }
                } else {
                    button { class: "danger", onclick: move |_| confirm.set(true), "Delete" }
                }
            }
        }
    }
}

/// What a portal request asks for, in a few words.
fn describe(r: &PortalRequestKind) -> String {
    match r {
        PortalRequestKind::ClaimSubdomain { name } => format!("subdomain {name}"),
        PortalRequestKind::CreateAccount { name, .. } => format!("account {name}"),
        PortalRequestKind::ClaimAuthor { handle } => format!("claim {handle}"),
        other => format!("{other:?}"),
    }
}

/// Who asked, and when.
fn requester(r: &fedlink_core::admin::PendingRequest) -> String {
    let short: String = r.persona.chars().take(8).collect();
    match &r.subdomain {
        Some(sub) => format!(" · {sub} · {short}… · {}", ago(r.at)),
        None => format!(" · {short}… · {}", ago(r.at)),
    }
}

#[component]
fn PortalCard(portal: PortalStatus, on_change: EventHandler<Result<(), String>>) -> Element {
    let auto = portal.settings.auto_approve;
    rsx! {
        div { class: "card",
            div { class: "row",
                strong { "Portal" }
                a { href: "{portal.url}", target: "_blank", "open on your node" }
            }
            p { class: "muted", "Badge holders sign in with Viso and ask for a subdomain and accounts. Meta contract " code { "{portal.meta}" } }
            label {
                input {
                    r#type: "checkbox",
                    checked: auto,
                    onchange: move |e| async move { on_change.call(set_auto_approve(e.checked()).await) },
                }
                " Approve requests automatically"
            }
            if portal.pending.is_empty() {
                p { class: "muted", "No requests waiting." }
            } else {
                h3 { "Waiting for you" }
                for r in portal.pending.clone() {
                    div { class: "row pending",
                        span {
                            strong { {describe(&r.request)} }
                            span { class: "muted", {requester(&r)} }
                        }
                        span { class: "actions",
                            button {
                                class: "primary",
                                onclick: {
                                    let (k, i) = (r.app_key.clone(), r.id.clone());
                                    move |_| {
                                        let (k, i) = (k.clone(), i.clone());
                                        async move { on_change.call(decide(k, i, true).await) }
                                    }
                                },
                                "Approve"
                            }
                            button {
                                class: "danger",
                                onclick: {
                                    let (k, i) = (r.app_key.clone(), r.id.clone());
                                    move |_| {
                                        let (k, i) = (k.clone(), i.clone());
                                        async move { on_change.call(decide(k, i, false).await) }
                                    }
                                },
                                "Reject"
                            }
                        }
                    }
                }
            }
            if !portal.personas.is_empty() {
                details {
                    summary { class: "muted", "{portal.personas.len()} signed-in personas" }
                    ul { class: "accounts",
                        for p in portal.personas.iter() {
                            li {
                                code { {p.persona.chars().take(12).collect::<String>()} "…" }
                                span { class: "muted", " · {p.proof}" }
                                if let Some(sub) = &p.subdomain { span { " · {sub}" } }
                                if !p.accounts.is_empty() { span { class: "muted", {format!(" · {}", p.accounts.join(", "))} } }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn opt(s: String) -> Option<String> {
    let s = s.trim().to_owned();
    (!s.is_empty()).then_some(s)
}

#[component]
fn SourceForm(editing: Editing, kinds: Vec<String>, on_done: EventHandler<bool>) -> Element {
    let initial = editing.config.clone();
    let mut name = use_signal(|| initial.name.clone());
    let mut display_name = use_signal(|| initial.display_name.clone().unwrap_or_default());
    let mut summary = use_signal(|| initial.summary.clone().unwrap_or_default());
    let mut site = use_signal(|| initial.site.clone().unwrap_or_default());
    let mut feed_path = use_signal(|| initial.feed_path.clone().unwrap_or_default());
    let mut owner_key = use_signal(|| initial.owner_key.clone().unwrap_or_default());
    let mut extracted = use_signal(|| initial.contract.is_some());
    let mut contract = use_signal(|| initial.contract.clone().unwrap_or_default());
    let mut kind = use_signal(|| initial.kind.clone().unwrap_or_default());
    let mut enabled = use_signal(|| initial.enabled);
    let mut error = use_signal(|| None::<String>);
    let new = editing.new;

    let submit = move |e: FormEvent| async move {
        e.prevent_default();
        // Only the chosen type's fields are sent.
        let (feed, ext) = (!extracted(), extracted());
        let config = SourceConfig {
            name: name().trim().to_owned(),
            display_name: opt(display_name()),
            summary: opt(summary()),
            site: opt(site()).filter(|_| feed),
            feed_path: opt(feed_path()).filter(|_| feed),
            owner_key: opt(owner_key()).filter(|_| feed),
            contract: opt(contract()).filter(|_| ext),
            kind: opt(kind()).filter(|_| ext),
            enabled: enabled(),
        };
        // Same checks as the bridge, before the round trip.
        if let Some(p) = config.problem() {
            error.set(Some(p));
            return;
        }
        match save(config, new).await {
            Ok(()) => on_done.call(true),
            Err(e) => error.set(Some(e)),
        }
    };

    rsx! {
        form { class: "card", onsubmit: submit,
            h2 { if new { "New source" } else { "Edit {initial.name}" } }
            label { "Account name (a-z, 0-9, _)"
                input { r#type: "text", value: "{name}", disabled: !new, oninput: move |e| name.set(e.value()) }
            }
            label { "Display name"
                input { r#type: "text", value: "{display_name}", oninput: move |e| display_name.set(e.value()) }
            }
            label { "Profile text (HTML)"
                textarea { rows: 3, value: "{summary}", oninput: move |e| summary.set(e.value()) }
            }
            label { "Source type"
                select {
                    onchange: move |e| extracted.set(e.value() == "extracted"),
                    option { value: "feed", selected: !extracted(), "Website feed and/or owner outbox" }
                    option { value: "extracted", selected: extracted(), "Extracted contract (an account per author)" }
                }
            }
            if extracted() {
                label { "Contract (instance id): a River room, Freebird feed, Calliope board, website, …"
                    input { r#type: "text", value: "{contract}", oninput: move |e| contract.set(e.value()) }
                }
                label { "Kind"
                    select {
                        onchange: move |e| kind.set(e.value()),
                        option { value: "", selected: kind().is_empty(), "Detect" }
                        for k in kinds {
                            option { value: "{k}", selected: kind() == k, "{k}" }
                        }
                    }
                }
                p { class: "muted",
                    "A multi-user contract (a River room, a Calliope board or thread, a directory) gets the extractor subdomain {name}.domain: "
                    "an account per author, plus @{name}@{name}.domain boosting them all. Subdomains need wildcard DNS and TLS. "
                    "Single-author contracts (feeds, profiles, websites) belong to their owners: they link them to an account on their user subdomain in the portal."
                }
            } else {
                label { "Freenet website (contract id)"
                    input { r#type: "text", value: "{site}", oninput: move |e| site.set(e.value()) }
                }
                label { "Feed path inside the website (RSS, Atom or JSON Feed)"
                    input { r#type: "text", value: "{feed_path}", placeholder: "feed.xml", oninput: move |e| feed_path.set(e.value()) }
                }
                label { "Owner public key (reads their outbox: posts, follows, deletes)"
                    input { r#type: "text", value: "{owner_key}", oninput: move |e| owner_key.set(e.value()) }
                }
            }
            label {
                input { r#type: "checkbox", checked: enabled(), onchange: move |e| enabled.set(e.checked()) }
                " Enabled"
            }
            if let Some(e) = error() {
                p { class: "error", "{e}" }
            }
            div { class: "actions",
                button { class: "primary", r#type: "submit", "Save" }
                button { r#type: "button", onclick: move |_| on_done.call(false), "Cancel" }
            }
        }
    }
}

/// "5 min ago" from unix seconds.
fn ago(at: i64) -> String {
    let now = (js_sys::Date::now() / 1000.0) as i64;
    match now - at {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86_400 => format!("{} h ago", s / 3600),
        s => format!("{} d ago", s / 86_400),
    }
}
