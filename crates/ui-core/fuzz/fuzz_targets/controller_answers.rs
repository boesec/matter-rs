//! Feeds arbitrary bytes as the answers of the controller to the controller page of the web
//! UI. They carry what devices reported and may come from a later service: reading them,
//! following a commissioning with them and putting them into words must never panic, and what
//! an administrator calls itself, or a node is called in topics, must never reach the page with a character that hides.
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
    Administrators, Admins, Board, BorderRouters, Choice, Commissioning, Controller, Desk,
    Discovery, Exposure, Lending, Networks, NodeDetail, Nodes, OpenedRadio, OpenedWindow, Outcome,
    Outside, Over, OwnAction, OwnAnswer, OwnState, OwnUpdates, PageAddress, Plan, Presence, RadioChange, Removal, Survey, ThreadNetwork,
    ThreadNetworks, Window, words,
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
    let mut own = OwnUpdates::default();
    let number = own.ask();
    own.answered(number, parse(&response));
    if let Some(OwnState::Known(service)) = own.state() {
        let mut said = vec![words::own_state(service).0, words::own_progress(service)];
        said.extend(words::own_off(service));
        said.extend(words::own_explained(service));
        said.extend(service.last.as_ref().map(|last| words::own_ended(last).0));
        for text in said {
            assert!(!text.is_empty());
            assert_eq!(visible(&text), text);
        }
        assert!(service.percent().is_none_or(|percent| percent <= 100));
        let offered = service.offer.as_ref().and_then(|offer| offer.version.number);
        own.confirm_install();
        assert_eq!(own.confirmed().is_some(), offered.is_some());
    }
    for action in [OwnAction::Check, OwnAction::Allow, OwnAction::Install, OwnAction::Cancel] {
        own.acted(action, &parse::<OwnAnswer>(&response));
        assert!(own.notice().is_some_and(|(text, _)| !text.is_empty()));
    }
    let mut outside = Outside::default();
    let number = outside.ask();
    outside.answered(number, parse::<Exposure>(&response));
    assert!(!outside.is_changed());
    for choice in [Choice::Nothing, Choice::All, Choice::Single] {
        outside.choose(choice);
        outside.type_topic("attic");
        // The answer to a question before the change is what the change is about: it is sent
        // or asked about, and when it was asked about, the second time sends it.
        for _ in 0..2 {
            let Some(number) = outside.save() else {
                continue;
            };
            let request = outside.read_before_saving(2, number, parse(&response));
            assert!(!(request.is_some() && outside.asking().is_some()));
            // A change names the version of the settings it was made for, if there is one.
            if let (Some(request), Some(current)) = (&request, outside.current()) {
                assert_eq!(request.if_match, current.etag);
            }
            let question = outside.asking().map(words::exposure_question);
            for (_, fact) in question.iter().flatten().flat_map(|(_, facts)| facts) {
                assert_eq!(&visible(fact), fact);
            }
        }
    }
    if let Some(current) = outside.current() {
        assert_eq!(
            visible(&words::topic(current.topic.as_deref())),
            words::topic(current.topic.as_deref())
        );
        let _ = words::without_part(&current.without_part());
        let without_room = current.without_room();
        assert_eq!(
            words::without_room(current).is_some(),
            !without_room.is_empty()
        );
        for part in current.parts.iter().flatten() {
            // Bridged on is said only when the service said that it is.
            let (text, _) = words::part_state(part, part.bridged);
            assert_eq!(
                text == "bridged on",
                part.bridged == Some(true) && part.outcome == Some(Outcome::Bridged)
            );
        }
        for other in &current.not_exposed {
            let _ = words::device_types(other);
        }
    }
    radios(&response);
    if let Ok(removal) = parse::<Removal>(&response) {
        let _ = words::removal(&removal);
    }
});

/// The answers about Bluetooth, lent radios and Thread. What a radio, a border router or a
/// network calls itself is put into words without a character that hides.
fn radios(response: &Response) {
    let controller = parse::<Controller>(response).ok();
    let bluetooth = controller.as_ref().and_then(|c| c.bluetooth.as_ref());
    let thread = controller.as_ref().and_then(|c| c.thread.as_ref());
    let radio = thread.and_then(|thread| thread.radio.as_ref());
    let network = radio.and_then(|radio| radio.network.as_ref());
    let mut said = vec![
        words::usual_network(bluetooth, thread),
        words::radio_network(network),
    ];
    // Bluetooth that cannot be used has a reason, and one that can be used offers its places.
    assert!(!words::bluetooth_state(bluetooth).0.is_empty());
    said.extend(words::bluetooth_reason(bluetooth));
    said.extend(words::only_network(bluetooth));
    let setup = controller.as_ref().and_then(|c| c.setup.as_ref());
    said.push(String::from(words::not_lent(setup)));
    said.extend(words::no_thread(thread, setup));
    said.extend(words::no_radio(radio, setup).map(String::from));
    said.extend(words::leaving(network));
    if let Some(radio) = radio {
        said.push(words::radio_state(radio).0);
        said.extend(words::radio_reason(radio));
    }
    if let Ok(found) = parse::<Discovery>(response) {
        said.push(words::nothing_found(&found, Some(Over::Both), bluetooth));
        said.extend(words::not_searched(&found));
        for device in found.devices.iter().flatten() {
            said.push(words::medium(device.medium.as_deref()));
        }
    }

    let page = PageAddress {
        protocol: String::from("http:"),
        host: String::from("bridge.example:8080"),
        path: String::from("/"),
    };
    let mut lending = Lending::default();
    let clock = (Duration::ZERO, Duration::from_secs(1));
    lending.opened(15, clock, &page, 0, parse::<OpenedRadio>(response));
    // The command is shown with the time left, and never one without the other.
    assert_eq!(
        lending.command().is_some(),
        lending.seconds_left().is_some()
    );
    said.extend(lending.command().map(|command| command.command.clone()));
    let lent = bluetooth.and_then(|bluetooth| bluetooth.lent.as_ref());
    said.extend(lent.map(words::lent));
    lending.seen(1, lent);
    lending.tick(Duration::MAX);
    assert!(lending.command().is_none());

    let mut networks = Networks::default();
    let number = networks.ask();
    networks.answered(number, parse::<ThreadNetworks>(response));
    let _ = networks.joinable();
    networks.imported(parse::<ThreadNetwork>(response));
    said.extend(networks.notice().map(|(text, _)| text.clone()));
    // A removal is sent, or refused until the user has heard of the radio: then it is asked
    // about once more, and never two things are said at once.
    networks.confirm("attic");
    for _ in 0..2 {
        let removing = networks.confirming();
        said.extend(
            removing
                .iter()
                .flat_map(|r| words::network_removal(r, thread)),
        );
        if networks.confirmed(thread).is_some() {
            networks.removed(parse::<ThreadNetwork>(response));
        }
        assert!(networks.confirming().is_none() || networks.notice().is_none());
        said.extend(networks.notice().map(|(text, _)| text.clone()));
    }
    if let Ok(routers) = parse::<BorderRouters>(response) {
        let routers = routers.border_routers.iter().flatten();
        said.extend(routers.map(words::border_router));
    }

    let mut desk = Desk::default();
    desk.looked(parse::<Survey>(response));
    desk.plan(Plan::new("", "", None));
    if desk.form().is_some() {
        desk.formed(parse::<ThreadNetwork>(response));
        said.extend(desk.notice().map(|(text, _)| text.clone()));
    }
    desk.leave(radio);
    let _ = desk.leaving(radio);
    desk.left(parse::<RadioChange>(response));
    said.extend(desk.notice().map(|(text, _)| text.clone()));
    desk.joined(parse::<RadioChange>(response));
    said.extend(desk.notice().map(|(text, _)| text.clone()));
    for text in said {
        assert_eq!(visible(&text), text);
    }
}
