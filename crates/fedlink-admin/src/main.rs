//! fedlink-bridge's admin UI: the bridged sources, their state, and editing them.
//! Talks to the bridge's admin API on the same origin.

#[cfg(target_arch = "wasm32")]
mod app;

#[cfg(target_arch = "wasm32")]
fn main() {
    dioxus::launch(app::App);
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!(
        "fedlink-admin runs in the browser: build it with `dx build --release -p fedlink-admin`"
    );
    std::process::exit(1);
}
