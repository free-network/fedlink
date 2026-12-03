//! The fedlink logo (`logo.svg` in this crate): a dashed circle, the anonymous
//! network, overlapping a solid one, the public web.

/// The logo as SVG markup; its ink turns light in a dark color scheme.
pub const LOGO_SVG: &str = include_str!("../logo.svg");

/// The stylesheet the admin UI, the portal and the homepage share.
pub const CSS: &str = include_str!("../style.css");

/// The headline and the line under it.
pub const HEADLINE: &str = "fedlink: Feds? No, federation!";
pub const TAGLINE: &str =
    "Give your Freenet presence an ActivityPub (Mastodon-compatible) presence on the internet.";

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
    fn favicon_is_a_plain_data_url() {
        let f = super::favicon();
        assert!(f.starts_with("data:image/svg+xml,%3Csvg"));
        assert!(!f.contains(['<', '>', '#', '"', '\n']));
    }
}
