//! Feeds arbitrary bytes as the answers of the controller to the controller page of the web
//! UI. They carry what devices reported and may come from a later service: reading them,
//! following a commissioning with them and putting them into words must never panic, and what
//! an administrator calls itself must never reach the page with a character that hides.
//!
//! The input is the status code class in the first byte and the body in the rest.
//!
//! Run with `cargo fuzz run controller_answers` from `crates/ui-core` (nightly toolchain,
//! Linux).
//!
//! The crate cannot forbid unsafe code like the workspace crates do: the `fuzz_target!` macro
//! expands to the `#[unsafe(no_mangle)]` entry point that libFuzzer calls.

#![no_main]

use core::time::Duration;

use libfuzzer_sys::fuzz_target;
use matter_rs_ui_core::api::{Response, Status, parse};
use matter_rs_ui_core::controller::{
    Administrators, Admins, Board, Commissioning, Controller, Discovery, NodeDetail, Nodes,
    OpenedWindow, Presence, Removal, Window, words,
};
use matter_rs_ui_core::text::visible;

fuzz_target!(|data: &[u8]| {
    let Some((kind, body)) = data.split_first() else {
        return;
    };
    let Ok(body) = core::str::from_utf8(body) else {
        return;
    };
    let response = Response {
        status: [200, 202, 401, 403, 409, 503][usize::from(kind % 6)],
        body: body.to_owned(),
    };

    let _ = Presence::Controller.after(&parse::<Status>(&response));
    let mut board = Board::default();
    let number = board.ask();
    board.answered(number, parse::<Controller>(&response));
    if let Some(controller) = board.controller() {
        let _ = words::controller_state(controller.state.as_deref());
        let _ = words::capacity(controller);
        let _ = words::trust_roots(controller);
        let _ = words::accepted_findings(controller);
        let _ = words::problems(controller);
        for removal in &controller.removals {
            let _ = words::removal(removal);
        }
    }
    if let Some(failure) = board.failure() {
        assert!(!words::failure(failure).is_empty());
    }
    if let Ok(commissioning) = parse::<Commissioning>(&response) {
        assert!(!words::commissioning(&commissioning).0.is_empty());
        board.commissioning_answered(commissioning);
        let number = board.ask();
        board.answered(number, parse(&response));
        assert!(!(board.is_lost() && board.is_following()));
    }
    if let Ok(nodes) = parse::<Nodes>(&response) {
        for node in nodes.nodes.unwrap_or_default() {
            let _ = words::node_name(node.node, node.label.as_deref());
            let _ = words::node_state(node.state.as_deref());
            let _ = words::freshness(node.freshness.as_deref());
        }
    }
    if let Ok(node) = parse::<NodeDetail>(&response) {
        for cluster in node.endpoints.iter().flatten().flat_map(|e| &e.clusters) {
            let _ = words::id(cluster.cluster);
            for attribute in &cluster.attributes {
                // A value that is there is shown, also when it is `null`.
                assert_eq!(
                    words::value(attribute.value.as_ref()).is_some(),
                    attribute.value.is_some()
                );
            }
        }
    }
    let mut window = Window::default();
    window.opened(
        15,
        Duration::ZERO,
        Duration::from_secs(1),
        parse::<OpenedWindow>(&response),
    );
    // A code is shown with the time left, and never one without the other.
    assert_eq!(window.code().is_some(), window.seconds_left().is_some());
    window.tick(Duration::MAX);
    if let Some((text, _)) = window.notice() {
        assert!(!text.is_empty());
    }
    let mut admins = Administrators::default();
    let number = admins.ask();
    admins.answered(number, parse::<Admins>(&response));
    if let Some(Ok(list)) = admins.list() {
        for admin in list.admins.iter().flatten() {
            for (_, fact) in words::admin_facts(admin) {
                assert_eq!(visible(&fact), fact);
            }
            assert!(!(admin.ours == Some(true) && admin.removal(2).is_some()));
        }
    }
    let _ = parse::<Discovery>(&response);
    if let Ok(removal) = parse::<Removal>(&response) {
        let _ = words::removal(&removal);
    }
});
