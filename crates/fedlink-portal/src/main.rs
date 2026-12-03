//! A fedlink bridge's Freenet page: people sign in with Viso and ask the
//! bridge for a subdomain (badge holders) and accounts (see `fedlink_core::portal`). The
//! bridge publishes it with its settings in `config.json`.

#[cfg(target_arch = "wasm32")]
mod app;
#[cfg(target_arch = "wasm32")]
mod net;

#[cfg(target_arch = "wasm32")]
fn main() {
    dioxus::launch(app::App);
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("fedlink-portal runs in the browser: build it with `nix build .#fedlink-portal`");
    std::process::exit(1);
}
