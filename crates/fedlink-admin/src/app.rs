use dioxus::prelude::*;
use fedlink_core::admin::{
    ApprovalMode, Ban, Decision, PortalSettings, PortalStatus, SourceConfig, SourceStatus, Status,
};
use fedlink_core::portal::Request as PortalRequestKind;
use gloo_net::http::{Request, Response};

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

async fn set_mode(mode: ApprovalMode) -> Result<(), String> {
    let req = Request::put("/api/portal/settings").json(&PortalSettings { mode });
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

/// Bans a persona with a reason it is shown, or (`None`) lifts the ban.
async fn set_ban(persona: String, reason: Option<String>) -> Result<(), String> {
    let url = format!("/api/portal/personas/{persona}/ban");
    let resp = match reason {
        Some(reason) => {
            Request::post(&url)
                .json(&Ban { reason })
                .map_err(|e| e.to_string())?
                .send()
                .await
        }
        None => Request::delete(&url).send().await,
    };
    check(resp).await.map(drop)
}

async fn set_disabled(name: String, disabled: bool) -> Result<(), String> {
    let url = format!("/api/accounts/{name}/disable");
    let resp = if disabled {
        Request::post(&url).send().await
    } else {
        Request::delete(&url).send().await
    };
    check(resp).await.map(drop)
}

async fn set_aliases(name: String, aliases: Vec<String>) -> Result<(), String> {
    let req = Request::put(&format!("/api/accounts/{name}/aliases"))
        .json(&fedlink_core::admin::Aliases { aliases })
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(drop)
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
    /// A multi-user contract on its own subdomain (`SubdomainForm`).
    multi: bool,
}

#[component]
fn Spinner() -> Element {
    rsx! { span { class: "spinner", aria_hidden: "true" } }
}

#[component]
pub fn App() -> Element {
    let mut status = use_resource(load);
    let mut editing = use_signal(|| None::<Editing>);
    let mut notice = use_signal(|| None::<String>);
    let mut syncing = use_signal(|| false);
    let domain = match &*status.read() {
        Some(Ok(s)) => s.domain.clone(),
        _ => String::new(),
    };

    let content = match &*status.read() {
        None => {
            rsx! { div { class: "loading", span { class: "spinner big", aria_hidden: "true" } "Loading the bridge…" } }
        }
        Some(Err(e)) => rsx! { p { class: "alert", "Cannot reach the bridge: {e}" } },
        Some(Ok(s)) => {
            let s = s.clone();
            rsx! {
                div { class: "page-header",
                    div {
                        h1 { "Sources" }
                        p { "Inbox key " code { "{s.bridge_key}" } }
                    }
                    div { class: "actions",
                        button {
                            disabled: syncing(),
                            onclick: move |_| async move {
                                syncing.set(true);
                                notice.set(sync_now().await.err());
                                status.restart();
                                syncing.set(false);
                            },
                            if syncing() { Spinner {} }
                            "Sync now"
                        }
                        button {
                            onclick: move |_| editing.set(Some(Editing {
                                config: SourceConfig { enabled: true, ..Default::default() },
                                new: true,
                                multi: true,
                            })),
                            "Add multi-user subdomain"
                        }
                        button {
                            class: "primary",
                            onclick: move |_| editing.set(Some(Editing {
                                config: SourceConfig { enabled: true, ..Default::default() },
                                new: true,
                                multi: false,
                            })),
                            "Add account"
                        }
                    }
                }
                if let Some(n) = notice() {
                    p { class: "alert", role: "alert", "{n}" }
                }
                if let Some(e) = editing() {
                    if e.multi {
                        SubdomainForm {
                            editing: e,
                            kinds: s.index_kinds.clone(),
                            domain: s.domain.clone(),
                            on_done: move |saved: bool| {
                                editing.set(None);
                                if saved {
                                    status.restart();
                                }
                            },
                        }
                    } else {
                        SourceForm {
                            editing: e,
                            on_done: move |saved: bool| {
                                editing.set(None);
                                if saved {
                                    status.restart();
                                }
                            },
                        }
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
                    div { class: "card",
                        p { class: "muted", "No sources yet. Add an account (a Freenet site with a feed, or an owner outbox), or a multi-user subdomain for a contract with many authors." }
                    }
                }
                for source in s.sources.clone() {
                    SourceCard {
                        key: "{source.config.name}",
                        bridge_key: s.bridge_key.clone(),
                        source: source.clone(),
                        on_edit: move |config: SourceConfig| {
                            let multi = config.contract.is_some();
                            editing.set(Some(Editing { config, new: false, multi }))
                        },
                        on_delete: move |name: String| async move {
                            notice.set(remove(name).await.err());
                            status.restart();
                        },
                        on_changed: move |result: Result<(), String>| {
                            notice.set(result.err());
                            status.restart();
                        },
                    }
                }
            }
        }
    };

    rsx! {
        document::Style { {fedlink_core::brand::CSS} }
        document::Link { rel: "icon", href: fedlink_core::brand::favicon() }
        header { class: "topbar",
            span { class: "logo", aria_hidden: "true", dangerous_inner_html: fedlink_core::brand::LOGO_SVG }
            span { class: "product", "fedlink" }
            span { class: "context", "Bridge admin" }
            span { class: "spacer" }
            span { class: "who", "{domain}" }
        }
        main { class: "page", {content} }
    }
}

#[component]
fn SourceCard(
    bridge_key: String,
    source: SourceStatus,
    on_edit: EventHandler<SourceConfig>,
    on_delete: EventHandler<String>,
    on_changed: EventHandler<Result<(), String>>,
) -> Element {
    let mut confirm = use_signal(|| false);
    let mut deleting = use_signal(|| false);
    let mut show_embed = use_signal(|| false);
    let c = source.config.clone();
    let last_sync = source.last_sync.map(ago).unwrap_or_else(|| "never".into());
    // An extracted index's replies land in its accounts' inboxes; the group's is shown.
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
        section { class: "card",
            div { class: "card-header",
                div { class: "title",
                    h2 { "{source.handle}" }
                    if c.enabled {
                        span { class: "badge ok", "Enabled" }
                    } else {
                        span { class: "badge neutral", "Disabled" }
                    }
                    if source.last_error.is_some() {
                        span { class: "badge err", "Sync error" }
                    }
                    if let Some(k) = &source.kind {
                        span { class: "badge info", "{k}" }
                    }
                }
                span { class: "muted", "Synced {last_sync}" }
            }
            if let Some(d) = &c.display_name {
                p { class: "muted", style: "margin: 0 0 .5rem", "{d}" }
            }
            if let Some(e) = &source.last_error {
                p { class: "alert", "{e}" }
            }
            div { class: "stats",
                div { class: "stat", span { class: "n", "{source.posts}" } span { class: "l", "Posts" } }
                div { class: "stat", span { class: "n", "{source.followers}" } span { class: "l", "Followers" } }
                div { class: "stat", span { class: "n", "{source.following}" } span { class: "l", "Following" } }
                div { class: "stat", span { class: "n", "{source.inbox}" } span { class: "l", "In inbox" } }
            }
            dl { class: "meta",
                if let Some(site) = &c.site {
                    dt { "Website" } dd { code { "{site}" } }
                    dt { "Feed" } dd { code { {c.feed_path.clone().unwrap_or_default()} } }
                }
                if let Some(owner) = &c.owner_key {
                    dt { "Owner outbox" } dd { code { "{owner}" } }
                }
                if let Some(contract) = &c.contract {
                    dt { "Contract" }
                    dd {
                        code { "{contract}" }
                        if c.kind.is_none() && source.kind.is_some() { span { class: "muted", " (kind detected)" } }
                    }
                }
                dt { if source.accounts.is_empty() { "Inbox shard" } else { "Group inbox shard" } }
                dd { code { "{source.inbox_id}" } }
            }
            match source.accounts.iter().find(|a| a.author.is_none()) {
                Some(group) => rsx! { Aliases { name: group.name.clone(), current: group.also_known_as.clone(), on_changed } },
                None => rsx! { Aliases { name: c.name.clone(), current: source.also_known_as.clone(), on_changed } },
            }
            if source.accounts.len() > 1 {
                details {
                    summary { "{source.accounts.len() - 1} author accounts" }
                    ul { class: "list",
                        for a in source.accounts.iter().filter(|a| a.author.is_some()) {
                            AccountRow { key: "{a.name}", account: a.clone(), on_changed }
                        }
                    }
                }
            }
            if show_embed() {
                p { class: "muted", "Show replies on the site: copy the widget files to " code { "fedlink/" } " and add" }
                pre { "{embed}" }
            }
            div { class: "actions", style: "margin-top: 1rem",
                button { onclick: move |_| on_edit.call(c.clone()), "Edit" }
                button { onclick: move |_| show_embed.toggle(), if show_embed() { "Hide widget" } else { "Widget code" } }
                if confirm() {
                    button {
                        class: "danger",
                        disabled: deleting(),
                        onclick: {
                            let name = source.config.name.clone();
                            move |_| {
                                deleting.set(true);
                                on_delete.call(name.clone())
                            }
                        },
                        if deleting() { Spinner {} }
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
        PortalRequestKind::ClaimSubdomain { name } => format!("Subdomain {name}"),
        PortalRequestKind::CreateAccount { name, .. } => format!("Account {name}"),
        PortalRequestKind::ClaimAuthor { handle } => format!("Claim {handle}"),
        other => format!("{other:?}"),
    }
}

/// Who asked, and when.
fn requester(r: &fedlink_core::admin::PendingRequest) -> String {
    let short: String = r.persona.chars().take(8).collect();
    match &r.subdomain {
        Some(sub) => format!("{sub} · persona {short}… · {}", ago(r.at)),
        None => format!("persona {short}… · {}", ago(r.at)),
    }
}

#[component]
fn PortalCard(portal: PortalStatus, on_change: EventHandler<Result<(), String>>) -> Element {
    let mode = portal.settings.mode;
    let modes = [
        (
            ApprovalMode::Manual,
            "Manual",
            "You approve every new subdomain and account.",
        ),
        (
            ApprovalMode::Llm,
            "LLM moderation",
            "An LLM checks names and profile text for profanity and inconsiderate language. What passes is approved at once; declined requests can be appealed to you.",
        ),
        (
            ApprovalMode::Allow,
            "Always allow",
            "Everything is approved at once.",
        ),
    ];
    let mut saving = use_signal(|| false);
    rsx! {
        section { class: "card",
            div { class: "card-header",
                div { class: "title",
                    h2 { "Portal" }
                    if portal.pending.is_empty() {
                        span { class: "badge neutral", "No requests waiting" }
                    } else {
                        span { class: "badge warn", "{portal.pending.len()} waiting" }
                    }
                }
                a { class: "button", href: "{portal.url}", target: "_blank", "Open on your node" }
            }
            p { class: "muted", style: "margin: 0",
                "Badge holders sign in with Viso and ask for a subdomain and accounts. Meta contract "
                code { "{portal.meta}" }
            }
            fieldset { class: "choices",
                legend { "New subdomains and accounts" if saving() { Spinner {} } }
                for (m, label, explain) in modes {
                    label { class: "check",
                        input {
                            r#type: "radio",
                            name: "approval-mode",
                            checked: mode == m,
                            disabled: saving() || (m == ApprovalMode::Llm && !portal.moderation_available),
                            onchange: move |_| async move {
                                saving.set(true);
                                on_change.call(set_mode(m).await);
                                saving.set(false);
                            },
                        }
                        span {
                            strong { "{label}" }
                            span { class: "hint",
                                "{explain}"
                                if m == ApprovalMode::Llm && !portal.moderation_available {
                                    " Needs [moderation] in fedlink.toml and OPENAI_API_KEY."
                                }
                            }
                        }
                    }
                }
            }
            if !portal.appeals.is_empty() {
                h3 { "Appeals" }
                ul { class: "list",
                    for r in portal.appeals.clone() {
                        PendingRow { key: "{r.app_key}{r.id}", request: r, on_change }
                    }
                }
            }
            if !portal.pending.is_empty() {
                h3 { "Waiting for you" }
                ul { class: "list",
                    for r in portal.pending.clone() {
                        PendingRow { key: "{r.app_key}{r.id}", request: r, on_change }
                    }
                }
            }
            if !portal.personas.is_empty() {
                details {
                    summary { "{portal.personas.len()} signed-in personas" }
                    ul { class: "list",
                        for p in portal.personas.clone() {
                            PersonaRow { key: "{p.persona}", persona: p, on_change }
                        }
                    }
                }
            }
        }
    }
}

/// A signed-in persona, with banning: the reason is shown on its portal page.
/// An author account of a multi-user source; the admin can turn it off (spam).
#[component]
fn AccountRow(
    account: fedlink_core::admin::AccountStatus,
    on_changed: EventHandler<Result<(), String>>,
) -> Element {
    let mut busy = use_signal(|| false);
    let a = account;
    let toggle = {
        let name = a.name.clone();
        let disabled = a.disabled;
        move |_| {
            let name = name.clone();
            async move {
                busy.set(true);
                let res = set_disabled(name, !disabled).await;
                busy.set(false);
                on_changed.call(res);
            }
        }
    };
    rsx! {
        li {
            span {
                strong { "{a.handle}" }
                if let Some(d) = &a.display_name { span { class: "muted", " · {d}" } }
                if a.disabled { " " span { class: "badge err", "Disabled" } }
                br {}
                span { class: "muted", "{a.posts} posts · {a.followers} followers · inbox "
                    code { "{a.inbox_id}" }
                }
                Aliases { name: a.name.clone(), current: a.also_known_as.clone(), on_changed }
            }
            button {
                class: if a.disabled { "" } else { "danger" },
                disabled: busy(),
                title: if a.disabled { "Post from this account again" } else { "Spam: withdraw its posts and post nothing more from it" },
                onclick: toggle,
                if busy() { Spinner {} }
                if a.disabled { "Enable" } else { "Disable" }
            }
        }
    }
}

/// The accounts an account also is (`alsoKnownAs`): those may move their
/// followers to it.
#[component]
fn Aliases(
    name: String,
    current: Vec<String>,
    on_changed: EventHandler<Result<(), String>>,
) -> Element {
    let mut text = use_signal(|| current.join(", "));
    let mut busy = use_signal(|| false);
    rsx! {
        form {
            class: "inline",
            onsubmit: move |e: FormEvent| {
                e.prevent_default();
                let name = name.clone();
                async move {
                    busy.set(true);
                    let aliases = text()
                        .split([',', '\n', ' '])
                        .map(str::trim)
                        .filter(|a| !a.is_empty())
                        .map(str::to_owned)
                        .collect();
                    let res = set_aliases(name, aliases).await;
                    busy.set(false);
                    on_changed.call(res);
                }
            },
            label {
                span { class: "muted", "Also known as " }
                input {
                    r#type: "text",
                    value: "{text}",
                    placeholder: "user@host: may move its followers here",
                    oninput: move |e| text.set(e.value()),
                }
            }
            button { r#type: "submit", disabled: busy(), if busy() { Spinner {} } "Save" }
        }
    }
}

#[component]
fn PersonaRow(
    persona: fedlink_core::admin::PersonaStatus,
    on_change: EventHandler<Result<(), String>>,
) -> Element {
    let mut reason = use_signal(String::new);
    let mut asking = use_signal(|| false);
    let mut busy = use_signal(|| false);
    let p = persona.clone();
    let key = persona.persona.clone();
    let send = move |r: Option<String>| {
        let key = key.clone();
        async move {
            busy.set(true);
            let res = set_ban(key, r).await;
            if res.is_ok() {
                asking.set(false);
                reason.set(String::new());
            }
            busy.set(false);
            on_change.call(res);
        }
    };
    let send2 = send.clone();
    rsx! {
        li {
            span {
                code { {p.persona.chars().take(12).collect::<String>()} "…" }
                if let Some(sub) = &p.subdomain { strong { " {sub}" } }
                if p.banned.is_some() { " " span { class: "badge err", "Banned" } }
                br {}
                span { class: "muted",
                    if p.proof.is_empty() { "no badge" } else { "{p.proof}" }
                    if !p.accounts.is_empty() { {format!(" · {}", p.accounts.join(", "))} }
                }
                if let Some(r) = &p.banned {
                    br {}
                    span { class: "muted", "Reason: {r}" }
                }
            }
            if p.banned.is_some() {
                button {
                    disabled: busy(),
                    onclick: move |_| send(None),
                    if busy() { Spinner {} }
                    "Lift ban"
                }
            } else if !asking() {
                button { class: "danger", onclick: move |_| asking.set(true), "Ban…" }
            }
            if asking() {
                div { class: "proof",
                    label { "Reason"
                        span { class: "hint", "Shown on the persona's fedlink page. Its open requests are refused and its accounts turned off until the ban is lifted." }
                        input { r#type: "text", value: "{reason}", oninput: move |e| reason.set(e.value()) }
                    }
                    div { class: "actions", style: "margin-top: .5rem",
                        button {
                            class: "danger",
                            disabled: busy() || reason().trim().is_empty(),
                            onclick: move |_| send2(Some(reason().trim().to_owned())),
                            if busy() { Spinner {} }
                            "Ban persona"
                        }
                        button { onclick: move |_| asking.set(false), "Cancel" }
                    }
                }
            }
        }
    }
}

#[component]
fn PendingRow(
    request: fedlink_core::admin::PendingRequest,
    on_change: EventHandler<Result<(), String>>,
) -> Element {
    // Which decision is under way, if any.
    let mut deciding = use_signal(|| None::<bool>);
    let r = request.clone();
    let decide_with = move |approve: bool| {
        let (k, i) = (r.app_key.clone(), r.id.clone());
        async move {
            deciding.set(Some(approve));
            on_change.call(decide(k, i, approve).await);
            deciding.set(None);
        }
    };
    let approve = decide_with.clone();
    let reject = decide_with;
    rsx! {
        li {
            span {
                strong { {describe(&request.request)} }
                br {}
                span { class: "muted", {requester(&request)} }
                if let Some(m) = &request.moderation {
                    br {}
                    if request.by_system {
                        span { class: "badge warn", "Appealed by the system" }
                        " "
                    }
                    span { class: "muted", "Moderation: {m}" }
                }
                if let Some(a) = &request.appeal {
                    br {}
                    span { "Appeal: “{a}”" }
                }
            }
            span { class: "actions",
                button {
                    class: "primary",
                    disabled: deciding().is_some(),
                    onclick: move |_| approve(true),
                    if deciding() == Some(true) { Spinner {} }
                    "Approve"
                }
                button {
                    class: "danger",
                    disabled: deciding().is_some(),
                    onclick: move |_| reject(false),
                    if deciding() == Some(false) { Spinner {} }
                    "Reject"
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
fn SourceForm(editing: Editing, on_done: EventHandler<bool>) -> Element {
    let initial = editing.config.clone();
    let mut name = use_signal(|| initial.name.clone());
    let mut display_name = use_signal(|| initial.display_name.clone().unwrap_or_default());
    let mut summary = use_signal(|| initial.summary.clone().unwrap_or_default());
    let mut site = use_signal(|| initial.site.clone().unwrap_or_default());
    let mut feed_path = use_signal(|| initial.feed_path.clone().unwrap_or_default());
    let mut owner_key = use_signal(|| initial.owner_key.clone().unwrap_or_default());
    let mut enabled = use_signal(|| initial.enabled);
    let mut error = use_signal(|| None::<String>);
    let mut saving = use_signal(|| false);
    let new = editing.new;

    let submit = move |e: FormEvent| async move {
        e.prevent_default();
        let config = SourceConfig {
            name: name().trim().to_owned(),
            display_name: opt(display_name()),
            summary: opt(summary()),
            site: opt(site()),
            feed_path: opt(feed_path()),
            owner_key: opt(owner_key()),
            contract: None,
            kind: None,
            // Portal accounts only: not the admin's.
            portal_outbox: false,
            enabled: enabled(),
        };
        // Same checks as the bridge, before the round trip.
        if let Some(p) = config.problem() {
            error.set(Some(p));
            return;
        }
        saving.set(true);
        let result = save(config, new).await;
        saving.set(false);
        match result {
            Ok(()) => on_done.call(true),
            Err(e) => error.set(Some(e)),
        }
    };

    rsx! {
        form { class: "card", onsubmit: submit,
            div { class: "card-header",
                h2 { if new { "New account" } else { "Edit {initial.name}" } }
            }
            div { class: "form-grid",
                label { "Account name"
                    span { class: "hint", "a-z, 0-9 and _; fixed once created" }
                    input { r#type: "text", value: "{name}", disabled: !new, oninput: move |e| name.set(e.value()) }
                }
                label { "Display name"
                    span { class: "hint", "Shown on profiles" }
                    input { r#type: "text", value: "{display_name}", oninput: move |e| display_name.set(e.value()) }
                }
            }
            label { "Profile text"
                span { class: "hint", "HTML" }
                textarea { rows: 3, value: "{summary}", oninput: move |e| summary.set(e.value()) }
            }
                div { class: "form-grid",
                    label { "Freenet website"
                        span { class: "hint", "Contract instance id" }
                        input { r#type: "text", value: "{site}", oninput: move |e| site.set(e.value()) }
                    }
                    label { "Feed path"
                        span { class: "hint", "RSS, Atom or JSON Feed inside the website" }
                        input { r#type: "text", value: "{feed_path}", placeholder: "feed.xml", oninput: move |e| feed_path.set(e.value()) }
                    }
                }
                label { "Owner public key"
                    span { class: "hint", "Reads their outbox: posts, follows, deletes" }
                    input { r#type: "text", value: "{owner_key}", oninput: move |e| owner_key.set(e.value()) }
                }
            label { class: "check",
                input { r#type: "checkbox", checked: enabled(), onchange: move |e| enabled.set(e.checked()) }
                "Enabled"
            }
            if let Some(e) = error() {
                p { class: "alert", role: "alert", style: "margin-top: 1rem", "{e}" }
            }
            div { class: "actions",
                button { class: "primary", r#type: "submit", disabled: saving(),
                    if saving() { Spinner {} }
                    "Save"
                }
                button { r#type: "button", onclick: move |_| on_done.call(false), "Cancel" }
            }
        }
    }
}

/// A multi-user contract (a room, a board, a directory) bridged on its own
/// subdomain: an account per author, and the group account boosting them.
#[component]
fn SubdomainForm(
    editing: Editing,
    kinds: Vec<String>,
    domain: String,
    on_done: EventHandler<bool>,
) -> Element {
    let initial = editing.config.clone();
    let new = editing.new;
    let mut name = use_signal(|| initial.name.clone());
    let mut display_name = use_signal(|| initial.display_name.clone().unwrap_or_default());
    let mut summary = use_signal(|| initial.summary.clone().unwrap_or_default());
    let mut contract = use_signal(|| initial.contract.clone().unwrap_or_default());
    let mut kind = use_signal(|| initial.kind.clone().unwrap_or_default());
    let mut enabled = use_signal(|| initial.enabled);
    let mut error = use_signal(|| None::<String>);
    let mut saving = use_signal(|| false);

    let submit = move |e: FormEvent| async move {
        e.prevent_default();
        if opt(contract()).is_none() {
            error.set(Some("the contract id is missing".into()));
            return;
        }
        let config = SourceConfig {
            name: name().trim().to_owned(),
            display_name: opt(display_name()),
            summary: opt(summary()),
            contract: opt(contract()),
            kind: opt(kind()),
            enabled: enabled(),
            ..Default::default()
        };
        if let Some(p) = config.problem() {
            error.set(Some(p));
            return;
        }
        saving.set(true);
        error.set(None);
        let result = save(config, new).await;
        saving.set(false);
        match result {
            Ok(()) => on_done.call(true),
            Err(e) => error.set(Some(e)),
        }
    };
    let sub = if name().trim().is_empty() {
        "name".to_owned()
    } else {
        name().trim().to_owned()
    };

    rsx! {
        form { class: "card", onsubmit: submit,
            div { class: "card-header",
                h2 { if new { "New multi-user subdomain" } else { "Edit {initial.name}.{domain}" } }
            }
            p { class: "muted", style: "margin-top: 0",
                "Bridges a contract with many authors on its own subdomain: an account per author as they appear, "
                "and @{sub}@{sub}.{domain} boosting them all. Needs wildcard DNS and TLS for *.{domain}."
            }
            fieldset { class: "plain", disabled: saving(),
                div { class: "form-grid",
                    label { "Subdomain"
                        span { class: "hint", "a-z, 0-9 and _; becomes {sub}.{domain}; fixed once created" }
                        input { r#type: "text", value: "{name}", disabled: !new, oninput: move |e| name.set(e.value()) }
                    }
                    label { "Contract"
                        span { class: "hint", "Instance id of a River room, Calliope board or thread, directory or index" }
                        input { r#type: "text", value: "{contract}", disabled: !new, oninput: move |e| contract.set(e.value()) }
                    }
                }
                label { "Kind"
                    span { class: "hint", "Detected from the contract unless set; only multi-user kinds" }
                    select {
                        disabled: !new,
                        onchange: move |e| kind.set(e.value()),
                        option { value: "", selected: kind().is_empty(), "Detect" }
                        for k in kinds {
                            option { value: "{k}", selected: kind() == k, "{k}" }
                        }
                    }
                }
                div { class: "form-grid",
                    label { "Group account name"
                        span { class: "hint", "Display name of @{sub}@{sub}.{domain}" }
                        input { r#type: "text", value: "{display_name}", oninput: move |e| display_name.set(e.value()) }
                    }
                    label { "Group profile text"
                        span { class: "hint", "HTML" }
                        input { r#type: "text", value: "{summary}", oninput: move |e| summary.set(e.value()) }
                    }
                }
                label { class: "check",
                    input { r#type: "checkbox", checked: enabled(), onchange: move |e| enabled.set(e.checked()) }
                    "Enabled"
                }
            }
            if saving() && new {
                div { class: "processing", style: "margin-top: 1rem", Spinner {} "Processing: checking the contract and creating {sub}.{domain}…" }
            }
            if let Some(e) = error() {
                p { class: "alert", role: "alert", style: "margin-top: 1rem", "{e}" }
            }
            div { class: "actions",
                button { class: "primary", r#type: "submit", disabled: saving(),
                    if saving() { Spinner {} }
                    if new { "Create subdomain" } else { "Save" }
                }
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
