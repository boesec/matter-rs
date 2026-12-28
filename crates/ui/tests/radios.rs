//! Bluetooth, lent radios, Wi-Fi credentials, Thread networks and the Thread radio on the
//! controller page: each request against the router of the management API with the reader of
//! the real service behind it, and the committed bundle in a headless Firefox.

#[path = "../../mgmt-api/tests/common/mod.rs"]
mod common;
mod controller;
#[cfg(target_os = "linux")]
mod firefox;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use common::{TOKEN, scratch};
use controller::{ControllerService, DATASET, DEVICE_CODE, SSID, WIFI_PASSWORD};
use matter_rs_engine::Secret;
use matter_rs_mgmt_api::router;
use matter_rs_ui_core::api::{Dataset, DeviceCode, Failure, Request, Response, Token};
use matter_rs_ui_core::controller::{
    BorderRouters, Commissioning, Controller, Desk, Discovery, JoinNetwork, Networks, NewNode,
    OpenedRadio, Over, Plan, RadioChange, Step, Survey, ThreadNetwork, ThreadNetworks, words,
};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Value, json};
use tower::ServiceExt as _;

/// The router over the fake controller, asked as the browser asks it.
struct Service {
    app: Router,
    source: Arc<ControllerService>,
}

fn service(name: &str) -> Service {
    let source = Arc::new(ControllerService::new(&scratch(name)));
    let token = Some(Secret::new(String::from(TOKEN)));
    Service {
        app: router(Arc::<ControllerService>::clone(&source), token),
        source,
    }
}

impl Service {
    async fn call<T: DeserializeOwned>(&self, request: Request) -> Result<T, Failure> {
        let request = request.with_token(Token::new(TOKEN).as_ref());
        let mut builder = axum::http::Request::builder()
            .method(request.method.name())
            .uri(&request.path)
            .header("host", "localhost:8080");
        for (name, value) in request.headers() {
            builder = builder.header(name, value);
        }
        let body = request.body.clone().map_or_else(Body::empty, Body::from);
        let mut outgoing = builder.body(body).expect("build the request");
        let peer: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
        outgoing.extensions_mut().insert(ConnectInfo(peer));
        let answer = self.app.clone().oneshot(outgoing).await.expect("an answer");
        let status = answer.status().as_u16();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .expect("read the body");
        request.answer(&Response {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }

    /// The one operation that was asked for since the last look.
    fn asked(&self) -> (String, Value) {
        let mut asked = self.source.world().take_asked();
        assert_eq!(asked.len(), 1, "{asked:?}");
        asked.remove(0)
    }
}

fn operation(name: &str, arguments: Value) -> (String, Value) {
    (name.to_owned(), arguments)
}

#[tokio::test]
async fn a_search_names_only_what_was_chosen() {
    let service = service("ui-radios-search");
    for (seconds, over, sent, listened) in [
        (None, None, json!({}), 15),
        (None, Some(Over::Network), json!({"over": "network"}), 5),
        (
            None,
            Some(Over::Bluetooth),
            json!({"over": "bluetooth"}),
            15,
        ),
        (
            Some(60),
            Some(Over::Both),
            json!({"window_s": 60, "over": "both"}),
            60,
        ),
    ] {
        let found: Discovery = service
            .call(Request::discover(seconds, over))
            .await
            .unwrap();
        assert_eq!(service.asked(), operation("discover", sent));
        assert_eq!(found.window_s, Some(listened));
    }
}

#[tokio::test]
async fn a_commissioning_carries_the_network_to_join() {
    let service = service("ui-radios-commission");
    let code = DeviceCode::new(DEVICE_CODE).unwrap();
    let usual = json!({"code": DEVICE_CODE, "label": null,
                       "exposure": {"mirrored": true, "set": true, "bridged": "none"}});
    let wifi = JoinNetwork::Wifi {
        ssid: String::from(SSID),
        password: String::from(WIFI_PASSWORD),
    };
    let open = JoinNetwork::Wifi {
        ssid: String::from(SSID),
        password: String::new(),
    };
    let thread = JoinNetwork::Thread(String::from("house"));
    for (over, network, more) in [
        (None, JoinNetwork::Unnamed, json!({})),
        (
            Some(Over::Both),
            wifi,
            json!({"over": "both", "wifi": {"ssid": SSID, "password": WIFI_PASSWORD}}),
        ),
        (
            Some(Over::Bluetooth),
            open,
            json!({"over": "bluetooth", "wifi": {"ssid": SSID}}),
        ),
        (
            Some(Over::Bluetooth),
            thread,
            json!({"over": "bluetooth", "thread": "house"}),
        ),
    ] {
        let request = Request::commission(&code, "", NewNode::default(), over, &network);
        let answer: Commissioning = service.call(request).await.unwrap();
        assert_eq!(answer.state.as_deref(), Some("succeeded"));
        let mut sent = usual.clone();
        for (key, value) in more.as_object().unwrap() {
            sent[key] = value.clone();
        }
        assert_eq!(service.asked(), operation("commission", sent));
    }
    // A name that is too long is refused by the service, which does not repeat it.
    let long = JoinNetwork::Wifi {
        ssid: SSID.repeat(3),
        password: String::from(WIFI_PASSWORD),
    };
    let request = Request::commission(&code, "", NewNode::default(), None, &long);
    let failure = service.call::<Commissioning>(request).await.unwrap_err();
    let said = words::failure(&failure);
    assert!(
        said.contains("1 to 32 bytes") && !said.contains("SECRET"),
        "{said}"
    );
}

#[tokio::test]
async fn a_radio_is_lent_and_the_way_in_closed() {
    let service = service("ui-radios-lend");
    let _: OpenedRadio = service.call(Request::open_radio(30)).await.unwrap();
    assert_eq!(
        service.asked(),
        operation("radio_open", json!({"minutes": 30}))
    );
    let state: Controller = service.call(Request::controller()).await.unwrap();
    assert_eq!(state.bluetooth.unwrap().lent.unwrap().open, Some(true));
    let _: IgnoredAny = service.call(Request::close_radio()).await.unwrap();
    assert_eq!(service.asked(), operation("radio_close", json!({})));
}

#[tokio::test]
async fn thread_networks_are_imported_chosen_and_removed() {
    let service = service("ui-radios-networks");
    let mut networks = Networks::default();

    let dataset = Dataset::new(DATASET).unwrap();
    let request = Request::import_network(&dataset, " a/b garden ", false);
    let answer = service.call::<ThreadNetwork>(request).await;
    assert_eq!(
        service.asked(),
        operation(
            "thread_import",
            json!({"dataset": DATASET, "name": "a/b garden", "default": false})
        )
    );
    networks.imported(answer);
    assert!(
        networks
            .notice()
            .unwrap()
            .0
            .contains("“a/b garden” was added")
    );

    let _: IgnoredAny = service
        .call(Request::default_network("a/b garden"))
        .await
        .unwrap();
    assert_eq!(
        service.asked(),
        operation("thread_default", json!({"name": "a/b garden"}))
    );
    let number = networks.ask();
    let list = service
        .call::<ThreadNetworks>(Request::thread_networks())
        .await;
    networks.answered(number, list);
    assert_eq!(networks.joinable(), ["house", "a/b garden"]);

    // The name comes through the address as it is.
    networks.confirm("a/b garden");
    let request = networks.confirmed(None).unwrap();
    networks.removed(service.call::<IgnoredAny>(request).await);
    assert_eq!(
        service.asked(),
        operation("thread_forget", json!({"name": "a/b garden"}))
    );
    assert_eq!(service.source.world().networks.len(), 1);

    // The radio is on the network, which the page has not heard of yet: the service refuses,
    // the user is told and confirms that too.
    service.source.world().radio = controller::radio(Some("house"));
    networks.confirm("house");
    let request = networks.confirmed(None).unwrap();
    networks.removed(service.call::<IgnoredAny>(request).await);
    assert_eq!(
        service.asked(),
        operation("thread_forget", json!({"name": "house"}))
    );
    let question = words::network_removal(networks.confirming().unwrap(), None).join(" ");
    assert!(question.contains("radio of this machine is on this network"));
    let request = networks.confirmed(None).unwrap();
    networks.removed(service.call::<IgnoredAny>(request).await);
    assert_eq!(
        service.asked(),
        operation("thread_forget", json!({"name": "house", "confirm": true}))
    );
    assert_eq!(networks.notice().unwrap().0, words::NETWORK_REMOVED);
    assert!(service.source.world().networks.is_empty());

    let routers: BorderRouters = service.call(Request::border_routers()).await.unwrap();
    assert_eq!(service.asked(), operation("thread_routers", json!({})));
    let routers = routers.border_routers.unwrap();
    assert_eq!(words::border_router(&routers[0]), "Example Speaker");
}

#[tokio::test]
async fn the_thread_radio_forms_joins_and_leaves() {
    let service = service("ui-radios-radio");
    let radio = || async {
        let state: Controller = service.call(Request::controller()).await.unwrap();
        state.thread.unwrap().radio.unwrap()
    };
    let mut desk = Desk::default();
    desk.looked(service.call::<Survey>(Request::survey()).await);
    assert_eq!(service.asked(), operation("thread_survey", json!({})));
    assert!(matches!(desk.step(), Step::Around(_)));
    desk.plan(Plan::new("home", "My home", Some(20)));
    let request = desk.form().unwrap();
    desk.formed(service.call(request).await);
    assert_eq!(
        service.asked(),
        operation(
            "thread_form",
            json!({"confirm": true, "name": "My home", "network_name": "home", "channel": 20})
        )
    );

    let on = radio().await;
    assert!(desk.can_leave(&on) && !desk.can_start(&on));
    let named = json!({"confirm": true, "extended_pan_id": "1122334455667788",
                       "name": "My home"});
    // The radio is on another network than the page knows: the service refuses it.
    service.source.world().radio = controller::radio(Some("house"));
    desk.leave(Some(&on));
    let request = desk.leaving(Some(&on)).unwrap();
    desk.left(service.call::<RadioChange>(request).await);
    assert_eq!(service.asked(), operation("thread_leave", named.clone()));
    assert_eq!(desk.notice().unwrap().0, words::LEFT_NOTHING);

    service.source.world().radio = controller::radio(Some("My home"));
    desk.leave(Some(&on));
    let request = desk.leaving(Some(&on)).unwrap();
    desk.left(service.call::<RadioChange>(request).await);
    assert_eq!(service.asked(), operation("thread_leave", named));
    assert!(desk.notice().unwrap().0.contains("“My home”"));

    assert!(desk.can_start(&radio().await));
    desk.joined(service.call(Request::join_network("house")).await);
    assert_eq!(
        service.asked(),
        operation("thread_join", json!({"name": "house"}))
    );
    assert!(desk.notice().unwrap().0.contains("joined"));
}

#[cfg(target_os = "linux")]
mod page {
    use super::{
        Arc, ControllerService, DATASET, DEVICE_CODE, SSID, TOKEN, Value, WIFI_PASSWORD, json,
        scratch,
    };
    use crate::controller::{LENDING_SECRET, radio};
    use crate::firefox::{Browser, serve, wait};

    /// The controller page of the fake service, with the token entered.
    struct Page {
        browser: Browser,
        source: Arc<ControllerService>,
    }

    fn page(name: &str, set: impl FnOnce(&ControllerService)) -> Option<Page> {
        let directory = scratch(name);
        let source = Arc::new(ControllerService::new(&directory));
        set(&source);
        let address = serve(Arc::<ControllerService>::clone(&source));
        let mut browser = Browser::open(&directory, address, "#/controller")?;
        // What the page writes to the console is kept for the test to look at.
        wait("the page is there", || {
            browser.try_element("//input[@id='token']").map(|_| ())
        });
        browser.script(
            "window.said = [];
             for (const name of ['log', 'info', 'warn', 'error', 'debug'])
                 window.console[name] = (...all) =>
                     window.said.push(all.map(String).join(' '));
             return null;",
        );
        browser.type_into("//input[@id='token']", TOKEN);
        browser.click("Use");
        Some(Page { browser, source })
    }

    impl Page {
        /// Waits until the page shows `sentence`.
        fn shows(&mut self, sentence: &str) {
            wait(&format!("the page says {sentence:?}"), || {
                let text = self.browser.text();
                text.contains(sentence).then_some(()).ok_or(text)
            });
        }

        fn has(&mut self, id: &str) -> bool {
            self.browser
                .script(&format!("return document.getElementById('{id}') !== null;"))
                == true
        }

        /// Chooses the entry with this value as a user does: the page is told.
        fn choose(&mut self, id: &str, value: &str) {
            wait(&format!("the choice {value:?} of {id}"), || {
                let chosen = self.browser.script(&format!(
                    "const field = document.getElementById('{id}');
                     if (!field) return null;
                     field.value = '{value}';
                     field.dispatchEvent(new Event('change', {{ bubbles: true }}));
                     return field.value;"
                ));
                (chosen == value).then_some(()).ok_or(chosen.to_string())
            });
        }

        fn choices(&mut self, id: &str) -> Value {
            self.browser.script(&format!(
                "return [...(document.getElementById('{id}')?.options ?? [])]
                     .map((option) => option.textContent);"
            ))
        }

        fn value(&mut self, id: &str) -> Value {
            self.browser.script(&format!(
                "return document.getElementById('{id}')?.value ?? null;"
            ))
        }

        fn write(&mut self, id: &str, text: &str) {
            self.browser
                .type_into(&format!("//input[@id='{id}']"), text);
        }

        /// Waits for the operation `name` and gives its arguments.
        fn asked(&mut self, name: &str) -> Value {
            wait(&format!("the operation {name}"), || {
                let asked = self.source.world().take_asked();
                match asked.as_slice() {
                    [(op, arguments)] if op == name => Ok(arguments.clone()),
                    other => Err(format!("{other:?}")),
                }
            })
        }

        /// That nothing was asked of the service that changes or searches something.
        fn nothing_asked(&mut self) {
            assert_eq!(self.source.world().take_asked(), []);
        }

        /// Everything the browser keeps or shows: the page and its fields, the address, the
        /// storages, the cookies and what went to the console.
        fn everything(&mut self) -> String {
            let seen = self.browser.script(
                "const page = window;
                 return JSON.stringify([
                     document.documentElement.outerHTML,
                     [...document.querySelectorAll('input, select, textarea')]
                         .map((field) => field.value),
                     String(location), document.title, document.cookie,
                     {...localStorage}, {...sessionStorage}, history.state, page.said,
                     performance.getEntriesByType('resource').map((entry) => entry.name),
                 ]);",
            );
            seen.as_str().expect("what the browser has").to_owned()
        }

        /// That `secret` is nowhere in the browser.
        fn nowhere(&mut self, secret: &str) {
            let seen = self.everything();
            // The one thing the tab keeps, so the look was at the right place.
            assert!(seen.contains(TOKEN), "{seen}");
            assert!(!seen.contains(secret), "{seen}");
        }
    }

    #[test]
    fn searching_and_commissioning_offer_what_bluetooth_allows() {
        let Some(mut page) = page("ui-radios-page-search", |_| ()) else {
            return;
        };
        page.shows("Commission a device");
        wait("the place can be chosen", || {
            let choices = page.choices("discover-over");
            (choices.as_array().map(Vec::len) == Some(3))
                .then_some(())
                .ok_or(choices.to_string())
        });
        // The usual time and both places: the time is the service's.
        page.browser.click("Find devices in pairing mode");
        assert_eq!(page.asked("discover"), json!({"over": "both"}));
        page.shows("answered on this network or over Bluetooth within 15 seconds");
        page.choose("discover-over", "network");
        page.choose("discover-window", "60");
        page.browser.click("Find devices in pairing mode");
        assert_eq!(
            page.asked("discover"),
            json!({"over": "network", "window_s": 60})
        );
        page.shows("answered on this network within 60 seconds");

        // A device on the network needs no network.
        assert!(page.has("device-network"));
        page.choose("commission-over", "network");
        wait("no network is asked for", || {
            (!page.has("device-network"))
                .then_some(())
                .ok_or(String::new())
        });
        page.choose("commission-over", "bluetooth");
        page.choose("device-network", "wifi");
        page.write("device-code", DEVICE_CODE);
        // Without a name nothing is sent, and nothing that was typed is lost.
        page.browser.click("Commission");
        page.shows("Enter the name of the Wi-Fi network");
        page.nothing_asked();
        assert_eq!(page.value("device-code"), DEVICE_CODE);
        page.write("wifi-ssid", SSID);
        page.write("wifi-password", WIFI_PASSWORD);
        let kind = "return document.getElementById('wifi-password').type";
        assert_eq!(page.browser.script(kind), "password");
        assert!(page.everything().contains(WIFI_PASSWORD));
        page.browser.click("Commission");
        let sent = page.asked("commission");
        assert_eq!(sent["over"], "bluetooth");
        assert_eq!(
            sent["wifi"],
            json!({"ssid": SSID, "password": WIFI_PASSWORD})
        );
        page.shows("The device was commissioned as node 2.");
        for secret in [DEVICE_CODE, SSID, WIFI_PASSWORD] {
            page.nowhere(secret);
        }

        // A stored Thread network.
        page.choose("device-network", "thread:house");
        page.write("device-code", DEVICE_CODE);
        page.browser.click("Commission");
        let sent = page.asked("commission");
        assert_eq!((&sent["thread"], sent.get("wifi")), (&json!("house"), None));

        // The radio goes: there is no choice any more, and the page says why.
        page.source.world().bluetooth = json!({"enabled": true, "available": false,
            "reason": "no-adapter", "message": "the Bluetooth service has no adapter",
            "default_wifi": false, "lent": null});
        page.shows("Bluetooth cannot be used. The Bluetooth service has no adapter.");
        page.shows("accepts no Bluetooth radios of other computers");
        for id in ["discover-over", "commission-over", "device-network"] {
            assert!(!page.has(id), "{id}");
        }
        // An older service does not say what it left out: the page goes by its state.
        page.source.world().older = true;
        page.browser.click("Find devices in pairing mode");
        assert_eq!(page.asked("discover"), json!({"window_s": 60}));
        page.shows("answered on this network within 60 seconds. Bluetooth was not searched.");
    }

    #[test]
    fn a_radio_is_lent_with_a_command_that_is_shown_once() {
        let Some(mut page) = page("ui-radios-page-lend", |_| ()) else {
            return;
        };
        page.shows("Lent radios: 0 of at most 4 connected, the way in is closed.");
        page.browser.click("Open the way in");
        assert_eq!(page.asked("radio_open"), json!({"minutes": 15}));
        page.shows("matter-ble-proxy --server ws://<address of this service>/api/v1/");
        page.shows(LENDING_SECRET);
        page.shows("the way in is open for 15 more minutes");
        page.browser.click("Close it and disconnect lent radios");
        page.asked("radio_close");
        page.shows("No computer is let in any more");
        page.nowhere(LENDING_SECRET);

        // Closed elsewhere: the command is worth nothing and goes.
        page.browser.click("Open the way in");
        page.shows(LENDING_SECRET);
        page.source.world().bluetooth["lent"]["open"] = json!(false);
        page.shows("The way in is closed and its address is worth nothing");
        page.nowhere(LENDING_SECRET);

        // Gone with the page, and not brought back by it.
        page.browser.click("Open the way in");
        page.shows(LENDING_SECRET);
        page.browser
            .script("location.hash = '#/status'; return null;");
        page.shows("Adapters");
        page.nowhere(LENDING_SECRET);
        page.browser
            .script("location.hash = '#/controller'; return null;");
        page.shows("the way in is open for 15 more minutes");
        page.nowhere(LENDING_SECRET);
        // Gone with the token, too.
        page.browser.click("Open the way in again (new command)");
        page.shows(LENDING_SECRET);
        page.browser.click("Forget");
        wait("the command is gone", || {
            let text = page.browser.text();
            (!text.contains(LENDING_SECRET)).then_some(()).ok_or(text)
        });
    }

    #[test]
    fn thread_networks_are_imported_and_removed_with_a_question() {
        let Some(mut page) = page("ui-radios-page-networks", |_| ()) else {
            return;
        };
        page.shows("house default");
        page.browser.click("Import the network");
        page.shows("Paste the dataset of the Thread network.");
        page.nothing_asked();
        page.write("thread-dataset", DATASET);
        page.write("thread-name", "garden");
        let kind = "return document.getElementById('thread-dataset').type";
        assert_eq!(page.browser.script(kind), "password");
        page.browser.click("Import the network");
        assert_eq!(
            page.asked("thread_import"),
            json!({"dataset": DATASET, "name": "garden", "default": false})
        );
        page.shows("The Thread network “garden” was added.");
        page.nowhere(DATASET);

        // A refusal is said, and the dataset is gone all the same.
        page.source.world().refusal =
            Some(("thread_import", "invalid_dataset", "the text is no dataset"));
        page.write("thread-dataset", DATASET);
        page.browser.click("Import the network");
        page.asked("thread_import");
        page.shows("The text is no dataset.");
        page.nowhere(DATASET);

        page.browser.click("Make it the default");
        assert_eq!(page.asked("thread_default"), json!({"name": "garden"}));
        page.shows("garden default");

        // Asked first, with what is lost; the network stays without a yes.
        let remove = "document.querySelector('[aria-label=\"Remove garden\"]').click();
                      return null;";
        page.browser.script(remove);
        page.shows("Remove the Thread network “garden” from this controller?");
        page.shows("Its dataset with the key is deleted here");
        page.shows("It is the default network.");
        page.browser.click("Keep it");
        page.nothing_asked();
        page.browser.script(remove);
        page.browser.click("Remove the network");
        assert_eq!(page.asked("thread_forget"), json!({"name": "garden"}));
        page.shows("The Thread network and its key were deleted here.");
        page.shows("house default");

        page.browser.click("Look for border routers");
        page.asked("thread_routers");
        page.shows("Hall speaker");
    }

    #[test]
    fn a_thread_network_is_formed_after_a_look_and_left_after_a_question() {
        let Some(mut page) = page("ui-radios-page-radio", |_| ()) else {
            return;
        };
        page.shows("ready, on no network");
        page.browser.click("Look around and form a new network");
        page.asked("thread_survey");
        page.shows("What is around");
        page.shows("-71 dBm");
        page.shows("Hall speaker");
        page.write("plan-network-name", "attic");
        page.choose("plan-channel", "20");
        page.browser.click("Continue");
        page.shows("Form the new Thread network “attic” on channel 20, kept here as “attic”?");
        page.shows("“house” is no longer the default");
        page.browser.click("Form none");
        page.nothing_asked();

        page.browser.click("Look around and form a new network");
        page.asked("thread_survey");
        page.browser.click("Continue");
        page.browser.click("Form the network");
        assert_eq!(
            page.asked("thread_form"),
            json!({"confirm": true, "name": "matter-rs", "network_name": "matter-rs"})
        );
        page.shows("The Thread network “matter-rs” was formed");
        page.shows("“matter-rs”, channel 15");

        page.browser.click("Leave the network");
        page.shows("Let the radio of this machine leave the Thread network “matter-rs”?");
        page.shows("The devices of the network are no longer reached through this machine.");
        page.browser.click("Stay on it");
        page.nothing_asked();
        page.browser.click("Leave the network");
        // On another network between question and answer: asked again, and nothing is sent.
        page.source.world().radio = radio(None);
        page.source.world().radio["role"] = json!("detached");
        page.shows("has a network and does not reach it");
        page.browser.click("Leave the network");
        page.shows("Nothing was sent; look at the question again.");
        page.nothing_asked();
        page.browser.click("Leave the network");
        assert_eq!(page.asked("thread_leave"), json!({"confirm": true}));
        page.shows("The radio left its Thread network.");

        page.choose("radio-network", "house");
        page.browser.click("Join this network");
        assert_eq!(page.asked("thread_join"), json!({"name": "house"}));
        page.shows("The radio joined the Thread network “house”.");
        // What is confirmed names the network the question was about.
        page.browser.click("Leave the network");
        page.browser.click("Leave the network");
        assert_eq!(
            page.asked("thread_leave"),
            json!({"confirm": true, "extended_pan_id": "1122334455667788", "name": "house"})
        );
        page.shows("The radio left the Thread network “house”");
    }

    #[test]
    fn the_page_goes_by_what_the_service_says_of_itself() {
        let Some(mut page) = page("ui-radios-page-setup", |source| {
            let mut world = source.world();
            world.bluetooth["lent"] = Value::Null;
            world.radio = Value::Null;
            world.setup = json!({"lent_radios": "not-configured", "thread": "present",
                                 "thread_radio": "not-built"});
            world.missed = json!({"over": "bluetooth", "reason": "no-adapter",
                                  "message": "no adapter answered"});
        }) else {
            return;
        };
        page.shows("This service accepts no Bluetooth radios of other computers");
        page.shows("This build of the service drives no Thread radio of its own");
        // The state says that Bluetooth is there and the answer that it was not searched,
        // which is said also beside the devices that were found.
        page.browser.click("Find devices in pairing mode");
        page.asked("discover");
        page.shows("Bluetooth was not searched. No adapter answered.");
        page.shows("0011223344556677");

        // A name no address can carry is refused before the dataset leaves its field.
        page.browser
            .type_into("//input[@id='thread-dataset']", DATASET);
        page.browser.type_into("//input[@id='thread-name']", "..");
        page.browser.click("Import the network");
        page.shows("A Thread network cannot be called `.` or `..`");
        page.nothing_asked();
        assert_eq!(page.value("thread-dataset"), DATASET);

        // The question names the radio, and only then the removal is confirmed for it.
        page.source.world().radio = radio(Some("house"));
        page.shows("“house”, channel 15");
        page.browser.script(
            "document.querySelector('[aria-label=\"Remove house\"]').click(); return null;",
        );
        page.shows("The Thread radio of this machine is on this network.");
        page.browser.click("Remove the network");
        assert_eq!(
            page.asked("thread_forget"),
            json!({"name": "house", "confirm": true})
        );
        page.shows("The Thread network and its key were deleted here.");
    }

    #[test]
    fn what_the_service_does_not_have_is_not_offered_and_the_page_says_why() {
        let Some(mut page) = page("ui-radios-page-without", |source| {
            let mut world = source.world();
            world.older = true;
            world.bluetooth = json!({"enabled": false, "available": false,
                "reason": "not-built", "message": "this build has no Bluetooth",
                "default_wifi": false, "lent": null});
            world.thread = Value::Null;
        }) else {
            return;
        };
        let absent = [
            "discover-over",
            "commission-over",
            "device-network",
            "lending-minutes",
            "thread-dataset",
            "thread-radio",
            "radio-network",
        ];
        page.shows("not part of this build");
        page.shows("Bluetooth cannot be used. This build has no Bluetooth.");
        page.shows("a build with the Cargo feature `ble-proxy`");
        page.shows("They need a build with the Cargo feature `thread`");
        for id in absent {
            assert!(!page.has(id), "{id}");
        }

        // The reason has a line of its own and does not come between a label and its field.
        let row = page.browser.script(
            "const middle = (element) => {
                 const box = element.getBoundingClientRect();
                 return box.top + box.height / 2;
             };
             const field = document.getElementById('discover-window');
             return Math.abs(middle(field) - middle(field.labels[0]));",
        );
        assert!(row.as_f64().is_some_and(|apart| apart < 5.0), "{row}");

        // Built, and not switched on.
        page.source.world().thread = json!({"enabled": false, "networks": null,
                                            "default": null, "error": null});
        page.shows("Thread networks are not switched on");
        // Switched on, without the radio in the build, then without one in the configuration.
        page.source.world().radio = Value::Null;
        page.source.world().thread = json!({"enabled": true, "error": null});
        page.shows("It needs a build with the Cargo feature `thread-radio`");
        assert!(page.has("thread-dataset") && !page.has("thread-radio"));
        page.source.world().radio = json!({"configured": false});
        page.shows("No Thread radio is set up");
        // Set up and down: the reason, and nothing to press.
        page.source.world().radio = json!({"configured": true, "state": "down",
            "settings": {"device": "/dev/ttyACM0"}, "reason": "radio-missing",
            "message": "the radio is missing", "exit_status": null});
        page.shows("The radio is missing. Devices on other networks are not affected.");
        assert!(!page.browser.text().contains("form a new network"));

        // An older service that says nothing of either: not said is not switched off.
        page.source.world().bluetooth = Value::Null;
        page.source.world().thread = Value::Null;
        page.shows("does not say whether it has Bluetooth");
        assert!(!page.browser.text().contains("Bluetooth cannot be used"));
        page.browser.click("Find devices in pairing mode");
        assert_eq!(page.asked("discover"), json!({}));
    }
}
