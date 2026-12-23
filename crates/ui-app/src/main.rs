//! The matter-rs web UI as a browser application (layer 6, optional).
//!
//! Leptos components, rendered in the browser, over the logic of `matter-rs-ui-core`: this
//! crate draws what that crate computes and carries its requests to the management API of the
//! service the page was loaded from. It talks to nothing else.
//!
//! `cargo xtask ui` compiles it to WebAssembly and writes the bundle that `matter-rs-ui`
//! embeds. A build for the host exists only so that the quality gate can lint the crate
//! without the WebAssembly target.
//!
//! **Secrets.** The management token is kept in the session storage of the browser tab
//! ([`session`]) and sent as a bearer header; the pairing codes live in the page that shows
//! them and are dropped with it. Neither is written to the console or anywhere else.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

mod app;
mod http;
mod pages;
mod session;

fn main() {
    if cfg!(target_arch = "wasm32") {
        leptos::mount::mount_to_body(app::App);
    } else {
        eprintln!(
            "matter-rs-ui-app is the browser application of the matter-rs web UI; build it \
             with `cargo xtask ui`"
        );
    }
}
