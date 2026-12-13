//! The fedlink logo (`logo.svg` in this crate): a dashed circle, the anonymous
//! network, overlapping a solid one, the public web.

/// The logo as SVG markup; its ink turns light in a dark color scheme.
pub const LOGO_SVG: &str = include_str!("../logo.svg");

/// The stylesheet the admin UI, the portal and the homepage share.
pub const CSS: &str = include_str!("../style.css");

/// The headline and the line under it.
pub const HEADLINE: &str = "fedlink: Federate your freenets";
pub const TAGLINE: &str =
    "Give your Freenet presence an ActivityPub (Mastodon-compatible) presence on the internet.";

/// A bridge someone runs for development: its accounts cannot federate.
pub fn is_dev_domain(domain: &str) -> bool {
    // A test bridge may give its port too (`localhost:8180`).
    let domain = domain.rsplit_once(':').map_or(domain, |(host, _)| host);
    domain == "localhost" || domain.ends_with(".localhost")
}

/// The warning a development bridge's pages carry.
pub const DEV_WARNING_TITLE: &str = "Development instance: not a public fedlink bridge";
pub const DEV_WARNING: &str = "This is someone's development bridge (its domain is localhost). Accounts made here cannot federate with the fediverse and may disappear at any time. Do not rely on it.";

/// The logo as a `data:` URL, for favicons.
pub fn favicon() -> String {
    let mut out = String::from("data:image/svg+xml,");
    for c in LOGO_SVG.trim().chars() {
        match c {
            '#' => out.push_str("%23"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '"' => out.push('\''),
            '%' => out.push_str("%25"),
            '\n' => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn dev_domains() {
        assert!(super::is_dev_domain("localhost") && super::is_dev_domain("ada.localhost"));
        assert!(super::is_dev_domain("localhost:8180"));
        assert!(!super::is_dev_domain("bridge.example.org"));
    }

    #[test]
    fn favicon_is_a_plain_data_url() {
        let f = super::favicon();
        assert!(f.starts_with("data:image/svg+xml,%3Csvg"));
        assert!(!f.contains(['<', '>', '#', '"', '\n']));
    }
}
