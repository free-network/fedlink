//! The drop-in widgets, mounted when the module loads.
//!
//! ```html
//! <div class="fedlink" data-bridge="BRIDGE_KEY" data-account="blog" data-post="POST_ID"></div>
//! <div class="fedlink-compose" data-delegate="fedlink/fedlink_delegate.wasm"></div>
//! <script type="module">import init from "./fedlink/fedlink_site.js"; init();</script>
//! ```
//!
//! `data-post` (optional) limits the replies to one post: a feed entry id or
//! an outbox entry id. Note contents are HTML sanitized by the bridge and
//! signed with its key, so they are inserted as HTML.

use std::rc::Rc;

use fedlink_core::{Command, Inbound};
use wasm_bindgen::prelude::*;
use web_sys::{Document, Element, Event, HtmlInputElement, HtmlTextAreaElement};

use crate::node::sleep;
use crate::{Site, reactions};

const REFRESH_MS: i32 = 60_000;
const DEFAULT_DELEGATE: &str = "fedlink/fedlink_delegate.wasm";

#[wasm_bindgen(start)]
pub fn start() {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let site = Rc::new(Site::new());
    for el in elements(&doc, ".fedlink") {
        wasm_bindgen_futures::spawn_local(replies(site.clone(), doc.clone(), el));
    }
    for el in elements(&doc, ".fedlink-compose") {
        wasm_bindgen_futures::spawn_local(compose(site.clone(), doc.clone(), el));
    }
}

fn elements(doc: &Document, selector: &str) -> Vec<Element> {
    let Ok(list) = doc.query_selector_all(selector) else {
        return Vec::new();
    };
    (0..list.length())
        .filter_map(|i| list.item(i)?.dyn_into::<Element>().ok())
        .collect()
}

fn el(doc: &Document, tag: &str, class: &str, text: Option<&str>) -> Element {
    let e = doc.create_element(tag).expect("valid tag");
    if !class.is_empty() {
        e.set_class_name(class);
    }
    if let Some(t) = text {
        e.set_text_content(Some(t));
    }
    e
}

fn show_error(doc: &Document, target: &Element, message: &str) {
    target.set_inner_html("");
    let _ = target.append_child(&el(
        doc,
        "p",
        "fedlink-error",
        Some(&format!("fedlink: {message}")),
    ));
}

fn date(unix: u64) -> String {
    js_sys::Date::new(&JsValue::from_f64(unix as f64 * 1000.0))
        .to_locale_string("default", &JsValue::UNDEFINED)
        .into()
}

async fn replies(site: Rc<Site>, doc: Document, target: Element) {
    let (Some(bridge), Some(account)) = (
        target.get_attribute("data-bridge"),
        target.get_attribute("data-account"),
    ) else {
        return show_error(&doc, &target, "set data-bridge and data-account");
    };
    let post = target.get_attribute("data-post");
    loop {
        match site.inbox(&bridge, &account).await {
            Ok(log) => render_replies(&doc, &target, &reactions(&log, post.as_deref())),
            Err(e) => show_error(&doc, &target, &e),
        }
        sleep(REFRESH_MS).await;
    }
}

fn render_replies(doc: &Document, target: &Element, r: &crate::Reactions) {
    target.set_inner_html("");
    let mut counts = Vec::new();
    if r.likes > 0 {
        counts.push(format!(
            "{} like{}",
            r.likes,
            if r.likes == 1 { "" } else { "s" }
        ));
    }
    if r.boosts > 0 {
        counts.push(format!(
            "{} boost{}",
            r.boosts,
            if r.boosts == 1 { "" } else { "s" }
        ));
    }
    if r.notes.is_empty() {
        counts.push("no replies yet".into());
    }
    let _ = target.append_child(&el(doc, "p", "fedlink-counts", Some(&counts.join(" · "))));
    for e in &r.notes {
        let Inbound::Note {
            actor,
            content,
            url,
            ..
        } = &e.item
        else {
            continue;
        };
        let article = el(doc, "article", "fedlink-note", None);
        let header = el(doc, "header", "", None);
        let who = el(
            doc,
            "a",
            "fedlink-author",
            Some(actor.name.as_deref().unwrap_or(&actor.handle)),
        );
        let _ = who.set_attribute("href", &actor.id);
        let _ = who.set_attribute("title", &actor.handle);
        let _ = header.append_child(&who);
        let when = el(doc, "a", "fedlink-date", Some(&date(e.at)));
        if let Some(u) = url {
            let _ = when.set_attribute("href", u);
        }
        let _ = header.append_child(&doc.create_text_node(" · "));
        let _ = header.append_child(&when);
        let body = el(doc, "div", "fedlink-content", None);
        body.set_inner_html(content);
        let _ = article.append_child(&header);
        let _ = article.append_child(&body);
        let _ = target.append_child(&article);
    }
}

async fn compose(site: Rc<Site>, doc: Document, target: Element) {
    let wasm = target
        .get_attribute("data-delegate")
        .unwrap_or_else(|| DEFAULT_DELEGATE.into());
    if let Err(e) = site.load_delegate(&wasm).await {
        return show_error(&doc, &target, &e);
    }
    match site.owner_key().await {
        Ok(Some(_)) => post_form(site, &doc, &target),
        Ok(None) => import_form(site, &doc, &target),
        Err(e) => show_error(&doc, &target, &e),
    }
}

fn form(doc: &Document, target: &Element, fields: &[Element], button: &str) -> (Element, Element) {
    target.set_inner_html("");
    let form = el(doc, "form", "fedlink-form", None);
    for f in fields {
        let _ = form.append_child(f);
    }
    let _ = form.append_child(&el(doc, "button", "", Some(button)));
    let status = el(doc, "p", "fedlink-status", None);
    let _ = form.append_child(&status);
    let _ = target.append_child(&form);
    (form, status)
}

fn on_submit(form: &Element, mut handler: impl FnMut() + 'static) {
    let cb = Closure::<dyn FnMut(Event)>::new(move |e: Event| {
        e.prevent_default();
        handler();
    });
    let _ = form.add_event_listener_with_callback("submit", cb.as_ref().unchecked_ref());
    // The form lives as long as the page.
    cb.forget();
}

fn import_form(site: Rc<Site>, doc: &Document, target: &Element) {
    let input = el(doc, "input", "", None);
    let _ = input.set_attribute("type", "password");
    let _ = input.set_attribute(
        "placeholder",
        "owner secret key (hex, from `fedlink keygen`)",
    );
    let (form, status) = form(doc, target, std::slice::from_ref(&input), "Import key");
    let input: HtmlInputElement = input.unchecked_into();
    let (doc, target) = (doc.clone(), target.clone());
    on_submit(&form, move || {
        let (site, doc, target, status, secret) = (
            site.clone(),
            doc.clone(),
            target.clone(),
            status.clone(),
            input.value(),
        );
        wasm_bindgen_futures::spawn_local(async move {
            match site.import_key(&secret).await {
                Ok(_) => post_form(site, &doc, &target),
                Err(e) => status.set_text_content(Some(&e)),
            }
        });
    });
}

fn post_form(site: Rc<Site>, doc: &Document, target: &Element) {
    let text = el(doc, "textarea", "", None);
    let _ = text.set_attribute("rows", "4");
    let _ = text.set_attribute("placeholder", "Write a post for the fediverse");
    let reply = el(doc, "input", "", None);
    let _ = reply.set_attribute("placeholder", "in reply to (ActivityPub URL, optional)");
    let (form, status) = form(doc, target, &[text.clone(), reply.clone()], "Post");
    let text: HtmlTextAreaElement = text.unchecked_into();
    let reply: HtmlInputElement = reply.unchecked_into();
    on_submit(&form, move || {
        let content = to_html(&text.value());
        if content.is_empty() {
            return;
        }
        let in_reply_to = Some(reply.value().trim().to_owned()).filter(|r| !r.is_empty());
        let (site, status, text) = (site.clone(), status.clone(), text.clone());
        status.set_text_content(Some("Publishing…"));
        wasm_bindgen_futures::spawn_local(async move {
            match site
                .publish(Command::Post {
                    content,
                    in_reply_to,
                })
                .await
            {
                Ok(_) => {
                    text.set_value("");
                    status.set_text_content(Some(
                        "Published; the bridge sends it out on its next sync.",
                    ));
                }
                Err(e) => status.set_text_content(Some(&e)),
            }
        });
    });
}

/// Plain text to HTML paragraphs.
fn to_html(text: &str) -> String {
    text.split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let p = p
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('\n', "<br>");
            format!("<p>{p}</p>")
        })
        .collect()
}
