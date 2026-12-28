//! Bluetooth and Thread on the controller page: what the service has, a Bluetooth radio that
//! another computer lends, the Thread networks and the Thread radio of the machine.
//!
//! What is offered, asked and said is decided in `matter-rs-ui-core` ([`Lending`],
//! [`Networks`], [`Desk`]). The command for the lending computer lives in the signal of
//! [`BluetoothView`] and is dropped with it; the dataset of a network is read from its field
//! when it is sent and is in no signal at all.

use std::time::Duration;

use leptos::ev;
use leptos::html::{Input, Select};
use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{Dataset, Failure, Request};
use matter_rs_ui_core::controller::{
    Bluetooth, Board, BorderRouter, BorderRouters, CHANNELS, DEFAULT_LENDING_MINUTES,
    DEFAULT_NETWORK_NAME, Desk, LENDING_MINUTES, Lending, Networks, Over, PageAddress, Plan, Setup,
    Step, Survey, Thread, ThreadNetwork, ThreadNetworks, ThreadRadio, check_new_name, words,
};
use matter_rs_ui_core::text::{Tone, visible, yes_no};
use serde::de::IgnoredAny;

use super::controller::{note, refusal};
use super::{Badge, now};
use crate::session::Session;

/// How often the time left is counted.
const TICK: Duration = Duration::from_secs(1);

/// What the page knows of Bluetooth and Thread, shared by the sections and the forms.
#[derive(Clone, Copy)]
pub(super) struct Radios {
    /// The Bluetooth of the service, as its state says.
    pub(super) bluetooth: Memo<Option<Bluetooth>>,
    /// Its Thread networks and radio.
    pub(super) thread: Memo<Option<Thread>>,
    /// Which of these parts the service has, as far as it says so.
    setup: Memo<Option<Setup>>,
    /// The list of the Thread networks.
    networks: RwSignal<Networks>,
    /// Counts what may have changed that list.
    changed: RwSignal<u32>,
}

impl Radios {
    /// Follows the state of `board`, and reads the list of the Thread networks whenever the
    /// state says something new of them.
    pub(super) fn follow(session: Session, board: RwSignal<Board>, has_token: Memo<bool>) -> Self {
        let of = move |board: &Board| board.controller().cloned().unwrap_or_default();
        let bluetooth = Memo::new(move |_| board.with(of).bluetooth);
        let thread = Memo::new(move |_| board.with(of).thread);
        let setup = Memo::new(move |_| board.with(of).setup);
        let networks = RwSignal::new(Networks::default());
        let changed = RwSignal::new(0_u32);
        let told = Memo::new(move |_| {
            thread.with(|thread| {
                words::no_thread(thread.as_ref(), None).is_none().then(|| {
                    thread
                        .as_ref()
                        .map(|thread| (thread.networks, thread.default.clone()))
                })
            })
        });
        Effect::new(move |_| {
            session.token.track();
            changed.track();
            if !has_token.get() || told.get().is_none() {
                // Whoever forgets the token leaves nothing behind that needed it.
                networks.update(Networks::forget);
                return;
            }
            let mut number = 0;
            networks.update_untracked(|networks| number = networks.ask());
            spawn_local(async move {
                let answer = session
                    .call::<ThreadNetworks>(Request::thread_networks())
                    .await;
                networks.update(|networks| networks.answered(number, answer));
            });
        });
        Self {
            bluetooth,
            thread,
            setup,
            networks,
            changed,
        }
    }

    /// The names of the Thread networks a device can be given.
    pub(super) fn joinable(self) -> Memo<Vec<String>> {
        Memo::new(move |_| self.networks.with(Networks::joinable))
    }
}

/// What the field holds, and empties it: for what is sent once and kept nowhere.
pub(super) fn take(field: NodeRef<Input>) -> Option<String> {
    let field = field.get_untracked()?;
    let text = field.value();
    field.set_value("");
    Some(text)
}

/// The field for the place to look in, where the service leaves a choice; otherwise why not.
#[component]
pub(super) fn PlaceField(
    id: &'static str,
    radios: Radios,
    chosen: RwSignal<Over>,
) -> impl IntoView {
    let places = Memo::new(move |_| {
        radios.bluetooth.with(|bluetooth| {
            bluetooth
                .as_ref()
                .map(Bluetooth::places)
                .unwrap_or_default()
        })
    });
    let reason = Memo::new(move |_| {
        radios
            .bluetooth
            .with(|bluetooth| words::only_network(bluetooth.as_ref()))
    });
    let choose = move |event| {
        if let Some(over) = Over::from_name(&event_target_value(&event)) {
            chosen.set(over);
        }
    };
    view! {
        {move || (!places.get().is_empty()).then(|| {
            let options = places
                .get()
                .iter()
                .map(|over| view! {
                    <option value=over.name() selected=*over == chosen.get_untracked()>
                        {words::place(*over)}
                    </option>
                })
                .collect_view();
            view! {
                <label for=id>"Where to look"</label>
                <select id=id on:change=choose>{options}</select>
            }
        })}
        {move || reason.get().map(|reason| view! { <p class="hint wide">{reason}</p> })}
    }
}

/// The place a request names: the chosen one where there was a choice, none otherwise.
pub(super) fn place(radios: Radios, chosen: RwSignal<Over>) -> Option<Over> {
    radios
        .bluetooth
        .with(|bluetooth| bluetooth.as_ref().is_some_and(|b| !b.places().is_empty()))
        .then(|| chosen.get())
}

/// Bluetooth: whether it can be used and why not, and lending a radio to the service.
#[component]
pub(super) fn BluetoothView(
    board: RwSignal<Board>,
    radios: Radios,
    has_token: Memo<bool>,
    on_change: Callback<()>,
) -> impl IntoView {
    let state = Memo::new(move |_| {
        radios
            .bluetooth
            .with(|bluetooth| words::bluetooth_state(bluetooth.as_ref()))
    });
    let reason = Memo::new(move |_| {
        radios
            .bluetooth
            .with(|bluetooth| words::bluetooth_reason(bluetooth.as_ref()))
    });
    // Whether radios can be lent; `None` when the service says nothing of Bluetooth at all.
    let lends = Memo::new(move |_| {
        radios
            .bluetooth
            .with(|bluetooth| bluetooth.as_ref().map(|bluetooth| bluetooth.lent.is_some()))
    });
    view! {
        <section>
            <h3>"Bluetooth"</h3>
            <p class="hint">{words::BLUETOOTH_PURPOSE}</p>
            <p id="bluetooth-state">
                {move || {
                    let (text, tone) = state.get();
                    view! { <Badge text tone /> }
                }}
            </p>
            {move || reason.get().map(|reason| view! { <p>{reason}</p> })}
            {move || lends.get().map(|lends| if lends {
                view! { <LendingView board radios has_token on_change /> }.into_any()
            } else {
                view! {
                    <h4>"Radio of another computer"</h4>
                    <p class="muted">
                        {move || radios.setup.with(|setup| words::not_lent(setup.as_ref()))}
                    </p>
                }
                    .into_any()
            })}
        </section>
    }
}

/// The address of the page, for a command that needs the address of the service.
fn page_address() -> PageAddress {
    let location = window().location();
    PageAddress {
        protocol: location.protocol().unwrap_or_default(),
        host: location.host().unwrap_or_default(),
        path: location.pathname().unwrap_or_default(),
    }
}

/// Lending a radio: opening the way in, its command once, closing it.
#[component]
fn LendingView(
    board: RwSignal<Board>,
    radios: Radios,
    has_token: Memo<bool>,
    on_change: Callback<()>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let lending = RwSignal::new(Lending::default());
    let minutes = NodeRef::<Select>::new();
    let busy = RwSignal::new(false);
    let idle = move || !busy.get() && has_token.get();
    let lent = Memo::new(move |_| radios.bluetooth.with(|b| b.as_ref()?.lent.clone()));

    let timer = set_interval_with_handle(
        move || {
            // The signal may be gone if the timer fires once more while the page is left.
            if lending.try_with_untracked(|lending| lending.command().is_some()) == Some(true) {
                lending.update(|lending| lending.tick(now()));
            }
        },
        TICK,
    );
    on_cleanup(move || {
        if let Ok(timer) = timer {
            timer.clear();
        }
    });
    // Whoever forgets the token leaves nothing behind that needed it.
    Effect::new(move |_| {
        if !has_token.get() {
            lending.update(Lending::forget);
        }
    });
    // The way in may have been closed elsewhere.
    Effect::new(move |_| {
        let known = board.with(Board::known);
        let lent = lent.get();
        lending.update(|lending| lending.seen(known, lent.as_ref()));
    });

    let open = move |event: ev::SubmitEvent| {
        event.prevent_default();
        let Some(minutes) = minutes
            .get_untracked()
            .and_then(|minutes| minutes.value().parse().ok())
        else {
            return;
        };
        busy.set(true);
        lending.update(Lending::asking);
        let sent = now();
        spawn_local(async move {
            let answer = session.call(Request::open_radio(minutes)).await;
            // Not if the token was forgotten or the page left meanwhile.
            if has_token.try_get_untracked() == Some(true) {
                let asked = board.with_untracked(Board::asked);
                lending.update(|lending| {
                    lending.opened(minutes, (sent, now()), &page_address(), asked, answer);
                });
            }
            let _ = on_change.try_run(());
            busy.set(false);
        });
    };
    let close = move |_| {
        busy.set(true);
        lending.update(Lending::asking);
        spawn_local(async move {
            let answer = session.call::<IgnoredAny>(Request::close_radio()).await;
            lending.update(|lending| lending.closed(answer));
            let _ = on_change.try_run(());
            busy.set(false);
        });
    };

    // Each part is drawn again only when it changes: the command not with every second.
    let command = Memo::new(move |_| lending.with(|lending| lending.command().cloned()));
    let left = Memo::new(move |_| lending.with(Lending::seconds_left));
    let notice = Memo::new(move |_| lending.with(|lending| lending.notice().cloned()));
    let can_close = Memo::new(move |_| {
        command.with(Option::is_some)
            || lent.with(|lent| lent.as_ref().is_some_and(|lent| lent.can_close()))
    });
    let choices = LENDING_MINUTES
        .map(|minutes| {
            view! {
                <option value=minutes.to_string() selected=minutes == DEFAULT_LENDING_MINUTES>
                    {format!("{minutes} minutes")}
                </option>
            }
        })
        .collect_view();

    view! {
        <h4>"Radio of another computer"</h4>
        <p class="hint">{words::LENDING_PURPOSE}</p>
        <p id="lent-radios">{move || lent.get().map(|lent| format!("Lent radios: {}.", words::lent(&lent)))}</p>
        {move || notice.get().map(note)}
        {move || command.get().map(|shown| view! {
            <p>{words::LENDING_COMMAND}</p>
            <p class="command" id="lending-command">{shown.command}</p>
            {shown.note.map(|note| view! { <p class="hint">{note}</p> })}
            <p>
                "Time left: "
                <span class="code" role="timer">
                    {move || left.get().map(words::time_left)}
                </span>
            </p>
        })}
        <form class="actions" on:submit=open>
            <label for="lending-minutes">"Open for"</label>
            <select node_ref=minutes id="lending-minutes">{choices}</select>
            <button type="submit" disabled=move || !idle()>
                {move || {
                    let open = lent.with(|lent| {
                        lent.as_ref().is_some_and(|lent| lent.open == Some(true))
                    });
                    if open {
                        "Open the way in again (new command)"
                    } else {
                        "Open the way in"
                    }
                }}
            </button>
            <Show when=move || can_close.get()>
                <button type="button" disabled=move || !idle() on:click=close>
                    "Close it and disconnect lent radios"
                </button>
            </Show>
            <Show when=move || busy.get()>
                <span class="muted">"Waiting for the service…"</span>
            </Show>
        </form>
    }
}

/// Thread: the networks the controller knows, and the radio of the machine.
#[component]
pub(super) fn ThreadView(
    radios: Radios,
    has_token: Memo<bool>,
    on_change: Callback<()>,
) -> impl IntoView {
    let missing = Memo::new(move |_| {
        let setup = radios.setup.get();
        radios
            .thread
            .with(|thread| words::no_thread(thread.as_ref(), setup.as_ref()))
    });
    let radio = Memo::new(move |_| radios.thread.with(|thread| thread.as_ref()?.radio.clone()));
    let no_radio = Memo::new(move |_| {
        let setup = radios.setup.get();
        radio.with(|radio| words::no_radio(radio.as_ref(), setup.as_ref()))
    });
    let switched_on = Memo::new(move |_| {
        radios.thread.with(|thread| {
            thread
                .as_ref()
                .is_some_and(|thread| thread.enabled != Some(false))
        })
    });
    view! {
        <section>
            <h3>"Thread"</h3>
            <p class="hint">{words::THREAD_PURPOSE}</p>
            {move || match missing.get() {
                Some(reason) => view! { <p class="muted">{reason}</p> }.into_any(),
                None => view! { <NetworksView radios has_token on_change /> }.into_any(),
            }}
            <Show when=move || switched_on.get()>
                <h4>"Thread radio of this machine"</h4>
                {move || match no_radio.get() {
                    Some(reason) => view! { <p class="muted">{reason}</p> }.into_any(),
                    None => view! { <RadioView radios radio has_token on_change /> }.into_any(),
                }}
            </Show>
        </section>
    }
}

/// The stored networks: the list, making one the default, removing one, importing another.
#[component]
fn NetworksView(radios: Radios, has_token: Memo<bool>, on_change: Callback<()>) -> impl IntoView {
    let session = expect_context::<Session>();
    let networks = radios.networks;
    let busy = RwSignal::new(false);
    let idle = move || !busy.get() && has_token.get();
    let ended = move || {
        radios.changed.update(|changed| *changed += 1);
        let _ = on_change.try_run(());
        busy.set(false);
    };

    let dataset = NodeRef::<Input>::new();
    let name = NodeRef::<Input>::new();
    let default = NodeRef::<Input>::new();
    let import = move |event: ev::SubmitEvent| {
        event.prevent_default();
        let (Some(name), Some(default)) = (name.get_untracked(), default.get_untracked()) else {
            return;
        };
        // Before the dataset is taken from its field: with another name it can be sent.
        if let Err(problem) = check_new_name(&name.value()) {
            networks.update(|networks| networks.say(problem));
            return;
        }
        let Some(dataset) = take(dataset).as_deref().and_then(Dataset::new) else {
            networks.update(|networks| networks.say(words::DATASET_MISSING));
            return;
        };
        let request = Request::import_network(&dataset, &name.value(), default.checked());
        name.set_value("");
        default.set_checked(false);
        busy.set(true);
        networks.update(Networks::asking);
        spawn_local(async move {
            let answer = session.call(request).await;
            networks.update(|networks| networks.imported(answer));
            ended();
        });
    };
    let set_default = Callback::new(move |name: String| {
        busy.set(true);
        networks.update(Networks::asking);
        spawn_local(async move {
            let answer = session
                .call::<IgnoredAny>(Request::default_network(&name))
                .await;
            networks.update(|networks| networks.default_set(&name, answer));
            ended();
        });
    });
    let remove = move |_| {
        let mut request = None;
        let thread = radios.thread.get_untracked();
        networks.update(|networks| request = networks.confirmed(thread.as_ref()));
        let Some(request) = request else {
            return;
        };
        busy.set(true);
        spawn_local(async move {
            let answer = session.call::<IgnoredAny>(request).await;
            networks.update(|networks| networks.removed(answer));
            ended();
        });
    };

    let list = Memo::new(move |_| networks.with(|networks| networks.list().cloned()));
    let notice = Memo::new(move |_| networks.with(|networks| networks.notice().cloned()));
    let question = Memo::new(move |_| {
        networks.with(|networks| {
            let removing = networks.confirming()?;
            Some(
                radios
                    .thread
                    .with(|thread| words::network_removal(removing, thread.as_ref())),
            )
        })
    });

    view! {
        <h4>"Thread networks"</h4>
        {move || notice.get().map(note)}
        {move || question.get().map(|question| view! {
            <div class="notice warning" role="group" aria-label="Remove a Thread network">
                {paragraphs(question)}
                <div class="actions">
                    <button type="button" class="attention" disabled=move || !idle() on:click=remove>
                        "Remove the network"
                    </button>
                    <button type="button" on:click=move |_| networks.update(Networks::keep)>
                        "Keep it"
                    </button>
                </div>
            </div>
        })}
        {move || match list.get() {
            _ if !has_token.get() => {
                view! { <p class="muted">"The networks are shown with the management token."</p> }
                    .into_any()
            }
            None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
            Some(Err(failure)) => note(refusal(&failure)).into_any(),
            Some(Ok(ThreadNetworks { networks: None })) => {
                view! { <p class="muted">"The service does not list its Thread networks."</p> }
                    .into_any()
            }
            Some(Ok(ThreadNetworks { networks: Some(entries) })) if entries.is_empty() => {
                view! { <p class="muted">"No Thread network is known yet."</p> }.into_any()
            }
            Some(Ok(ThreadNetworks { networks: Some(entries) })) => {
                let rows = entries
                    .into_iter()
                    .map(|entry| network_row(entry, networks, busy, set_default))
                    .collect_view();
                view! {
                    <div class="scroll">
                        <table id="thread-networks">
                            <thead>
                                <tr>
                                    <th>"Name"</th>
                                    <th>"Network name"</th>
                                    <th>"Channel"</th>
                                    <th>"PAN id"</th>
                                    <th>"Extended PAN id"</th>
                                    <th>"Key"</th>
                                    <th></th>
                                </tr>
                            </thead>
                            <tbody>{rows}</tbody>
                        </table>
                    </div>
                }
                    .into_any()
            }
        }}
        <h4>"Import a Thread network"</h4>
        <form class="fields" autocomplete="off" on:submit=import>
            <label for="thread-dataset">"Dataset of the network"</label>
            <input
                node_ref=dataset
                id="thread-dataset"
                type="password"
                autocomplete="off"
                spellcheck="false"
            />
            <label for="thread-name">"Name in this controller (optional)"</label>
            <input
                node_ref=name
                id="thread-name"
                type="text"
                autocomplete="off"
                maxlength="32"
            />
            <label class="check">
                <input node_ref=default type="checkbox" />
                <span>"Give it to new Thread devices by default"</span>
            </label>
            <button type="submit" disabled=move || !idle()>"Import the network"</button>
        </form>
        <p class="hint">
            "The dataset is the hexadecimal text the border router of the network gives out, in \
             its app or its settings (the active dataset). It holds the key of the network: the \
             field is emptied when it is sent, and it is never shown again."
        </p>
        <RoutersView has_token />
    }
}

fn paragraphs(sentences: Vec<String>) -> impl IntoView {
    sentences
        .into_iter()
        .map(|sentence| view! { <p>{sentence}</p> })
        .collect_view()
}

fn network_row(
    network: ThreadNetwork,
    networks: RwSignal<Networks>,
    busy: RwSignal<bool>,
    set_default: Callback<String>,
) -> impl IntoView {
    let (key, tone) = words::network_key(network.has_network_key);
    let is_default = network.default == Some(true);
    let actions = network.name.clone().map(|name| {
        let shown = visible(&name);
        let other = name.clone();
        let default = (!is_default).then(|| {
            view! {
                <button
                    type="button"
                    disabled=move || busy.get()
                    aria-label=format!("Make {shown} the default")
                    on:click=move |_| set_default.run(other.clone())
                >
                    "Make it the default"
                </button>
            }
        });
        view! {
            <div class="actions">
                {default}
                <button
                    type="button"
                    class="attention"
                    disabled=move || busy.get()
                    aria-label=format!("Remove {shown}")
                    on:click=move |_| networks.update(|networks| networks.confirm(&name))
                >
                    "Remove"
                </button>
            </div>
        }
    });
    view! {
        <tr>
            <td class="label">
                {words::or_unknown(network.name.as_deref())}
                {is_default.then(|| view! { " " <Badge text="default" tone=Tone::Good /> })}
            </td>
            <td>{words::or_unknown(network.network_name.as_deref())}</td>
            <td>{words::number(network.channel)}</td>
            <td class="value">{words::or_unknown(network.pan_id.as_deref())}</td>
            <td class="value">{words::or_unknown(network.extended_pan_id.as_deref())}</td>
            <td><Badge text=key tone /></td>
            <td>{actions}</td>
        </tr>
    }
}

/// Looking for the border routers on the local network.
#[component]
fn RoutersView(has_token: Memo<bool>) -> impl IntoView {
    let session = expect_context::<Session>();
    let busy = RwSignal::new(false);
    let found = RwSignal::new(None::<Result<BorderRouters, Failure>>);
    let look = move |_| {
        busy.set(true);
        found.set(None);
        spawn_local(async move {
            found.set(Some(session.call(Request::border_routers()).await));
            busy.set(false);
        });
    };
    view! {
        <h4>"Border routers"</h4>
        <p class="hint">
            "A Thread device is reached through a border router of its network: a hub or a smart \
             speaker, or this machine with a Thread radio."
        </p>
        <div class="actions">
            <button type="button" disabled=move || busy.get() || !has_token.get() on:click=look>
                "Look for border routers"
            </button>
            <Show when=move || busy.get()>
                <span class="muted">"Listening on the local network…"</span>
            </Show>
        </div>
        {move || found.get().map(|found| match found {
            Err(failure) => note(refusal(&failure)).into_any(),
            Ok(found) => routers_view(found.border_routers),
        })}
    }
}

fn routers_view(routers: Option<Vec<BorderRouter>>) -> AnyView {
    let Some(routers) = routers else {
        return view! { <p class="muted">{words::ROUTERS_NOT_SEARCHED}</p> }.into_any();
    };
    if routers.is_empty() {
        return view! { <p class="muted">{words::NO_BORDER_ROUTER}</p> }.into_any();
    }
    let rows = routers
        .into_iter()
        .map(|router| {
            view! {
                <tr>
                    <td class="label">{words::or_unknown(router.instance.as_deref())}</td>
                    <td>{words::border_router(&router)}</td>
                    <td>{words::or_unknown(router.network_name.as_deref())}</td>
                    <td class="value">{words::or_unknown(router.extended_pan_id.as_deref())}</td>
                    <td>{match router.known_as.as_deref() {
                        Some(name) => words::quoted(Some(name)),
                        None => String::from("not known"),
                    }}</td>
                </tr>
            }
        })
        .collect_view();
    view! {
        <div class="scroll">
            <table>
                <thead>
                    <tr>
                        <th>"Border router"</th>
                        <th>"Product"</th>
                        <th>"Its Thread network"</th>
                        <th>"Extended PAN id"</th>
                        <th>"Known here as"</th>
                    </tr>
                </thead>
                <tbody>{rows}</tbody>
            </table>
        </div>
    }
    .into_any()
}

/// The Thread radio of the machine: its state, and forming, joining and leaving a network.
#[component]
fn RadioView(
    radios: Radios,
    radio: Memo<Option<ThreadRadio>>,
    has_token: Memo<bool>,
    on_change: Callback<()>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let desk = RwSignal::new(Desk::default());
    // What the page waits for, in words.
    let waiting = RwSignal::new(None::<&'static str>);
    let idle = move || waiting.with(Option::is_none) && has_token.get();
    Effect::new(move |_| {
        if !has_token.get() {
            desk.update(Desk::forget);
        }
    });
    let ended = move || {
        radios.changed.update(|changed| *changed += 1);
        let _ = on_change.try_run(());
        waiting.set(None);
    };

    let look = move |_| {
        waiting.set(Some(
            "Listening to what is around; this takes some seconds…",
        ));
        desk.update(Desk::asking);
        spawn_local(async move {
            let answer = session.call::<Survey>(Request::survey()).await;
            // Not if the token was forgotten or the page left meanwhile.
            if has_token.try_get_untracked() == Some(true) {
                desk.update(|desk| desk.looked(answer));
            }
            waiting.set(None);
        });
    };
    let form = move |_| {
        let mut request = None;
        desk.update(|desk| request = desk.form());
        let Some(request) = request else {
            return;
        };
        waiting.set(Some("Forming the network; this can take two minutes…"));
        spawn_local(async move {
            let answer = session.call(request).await;
            desk.update(|desk| desk.formed(answer));
            ended();
        });
    };
    let leave = move |_| {
        let mut request = None;
        radio.with_untracked(|radio| {
            desk.update(|desk| request = desk.leaving(radio.as_ref()));
        });
        let Some(request) = request else {
            return;
        };
        waiting.set(Some("The radio leaves the network…"));
        spawn_local(async move {
            let answer = session.call(request).await;
            desk.update(|desk| desk.left(answer));
            ended();
        });
    };
    let chosen = NodeRef::<Select>::new();
    let join = move |event: ev::SubmitEvent| {
        event.prevent_default();
        let Some(name) = chosen.get_untracked().map(|chosen| chosen.value()) else {
            return;
        };
        waiting.set(Some(
            "The radio joins the network; this can take two minutes…",
        ));
        desk.update(Desk::asking);
        spawn_local(async move {
            let answer = session.call(Request::join_network(&name)).await;
            desk.update(|desk| desk.joined(answer));
            ended();
        });
    };

    // Each part is drawn again only when it changes, so that what was typed stays.
    let step = Memo::new(move |_| desk.with(|desk| desk.step().clone()));
    let notice = Memo::new(move |_| desk.with(|desk| desk.notice().cloned()));
    let ask_radio = move |ask: fn(&Desk, &ThreadRadio) -> bool| {
        radio.with(|radio| {
            radio
                .as_ref()
                .is_some_and(|radio| desk.with(|desk| ask(desk, radio)))
        })
    };
    let can_start = Memo::new(move |_| ask_radio(Desk::can_start));
    let can_leave = Memo::new(move |_| ask_radio(Desk::can_leave));
    let joinable = radios.joinable();
    let usual = Memo::new(move |_| {
        radios
            .thread
            .with(|thread| thread.as_ref()?.default.clone())
    });
    let question = Memo::new(move |_| match step.get() {
        Step::Forming(_, plan) => radios
            .thread
            .with(|thread| words::forming(&plan, thread.as_ref())),
        Step::Leaving(network) => words::leaving(network.as_ref()),
        _ => Vec::new(),
    });

    view! {
        {move || radio.get().map(|radio| radio_state(&radio))}
        {move || notice.get().map(note)}
        <Show when=move || waiting.with(Option::is_some)>
            <p class="muted">{move || waiting.get()}</p>
        </Show>
        {move || match step.get() {
            Step::Idle => ().into_any(),
            Step::Around(survey) => view! {
                {survey_view(survey)}
                <PlanForm desk idle=Signal::derive(idle) />
            }
                .into_any(),
            Step::Forming(survey, _) => view! {
                {survey_view(survey)}
                <div class="notice warning" role="group" aria-label="Form a Thread network">
                    {move || paragraphs(question.get())}
                    <div class="actions">
                        <button
                            type="button"
                            class="attention"
                            disabled=move || !idle()
                            on:click=form
                        >
                            "Form the network"
                        </button>
                        <button type="button" on:click=move |_| desk.update(Desk::back)>
                            "Change it"
                        </button>
                        <button type="button" on:click=move |_| desk.update(Desk::stop)>
                            "Form none"
                        </button>
                    </div>
                </div>
            }
                .into_any(),
            Step::Leaving(_) => view! {
                <div class="notice warning" role="group" aria-label="Leave the Thread network">
                    {move || paragraphs(question.get())}
                    <div class="actions">
                        <button
                            type="button"
                            class="attention"
                            disabled=move || !idle()
                            on:click=leave
                        >
                            "Leave the network"
                        </button>
                        <button type="button" on:click=move |_| desk.update(Desk::stop)>
                            "Stay on it"
                        </button>
                    </div>
                </div>
            }
                .into_any(),
        }}
        <Show when=move || can_start.get() && matches!(step.get(), Step::Idle)>
            {move || {
                let names = joinable.get();
                (!names.is_empty()).then(|| {
                    let options = names
                        .into_iter()
                        .map(|name| {
                            let selected = usual.with(|usual| usual.as_ref() == Some(&name));
                            view! {
                                <option value=name.clone() selected=selected>{visible(&name)}</option>
                            }
                        })
                        .collect_view();
                    view! {
                        <form class="actions" on:submit=join>
                            <label for="radio-network">"Stored network"</label>
                            <select node_ref=chosen id="radio-network">{options}</select>
                            <button type="submit" disabled=move || !idle()>
                                "Join this network"
                            </button>
                        </form>
                    }
                })
            }}
            <div class="actions">
                <button type="button" disabled=move || !idle() on:click=look>
                    "Look around and form a new network"
                </button>
            </div>
        </Show>
        <Show when=move || can_leave.get() && matches!(step.get(), Step::Idle)>
            <div class="actions">
                <button
                    type="button"
                    class="attention"
                    disabled=move || !idle()
                    on:click=move |_| radio.with_untracked(|radio| {
                        desk.update(|desk| desk.leave(radio.as_ref()));
                    })
                >
                    "Leave the network"
                </button>
            </div>
        </Show>
    }
}

fn radio_state(radio: &ThreadRadio) -> impl IntoView + use<> {
    let (text, tone) = words::radio_state(radio);
    let reason = words::radio_reason(radio).map(|reason| note((reason, Tone::Warning)));
    let running = radio.is_running().then(|| {
        view! {
            <dt>"Network"</dt>
            <dd>{words::radio_network(radio.network.as_ref())}</dd>
            <dt>"Firmware of the radio"</dt>
            <dd>{words::or_unknown(radio.radio_version.as_deref())}</dd>
            <dt>"Border router program"</dt>
            <dd>{words::or_unknown(radio.agent_version.as_deref())}</dd>
            <dt>"Devices it hears of its network"</dt>
            <dd>{words::number(radio.neighbours.as_ref().map(|all| all.len() as u64))}</dd>
        }
    });
    let neighbours = radio
        .neighbours
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|neighbour| view! {
            <tr>
                <td class="value">{words::or_unknown(neighbour.extended_address.as_deref())}</td>
                <td>{yes_no(neighbour.child)}</td>
                <td>{words::signal(neighbour.average_rssi)}</td>
                <td>{neighbour.age_s.map_or_else(
                    || String::from(words::UNKNOWN),
                    |age| format!("{age} s ago"),
                )}</td>
            </tr>
        })
        .collect::<Vec<_>>();
    let neighbours = (!neighbours.is_empty()).then(|| {
        view! {
            <div class="scroll">
                <table>
                    <thead>
                        <tr>
                            <th>"Device"</th>
                            <th>"Connected through this radio"</th>
                            <th>"Signal"</th>
                            <th>"Last heard"</th>
                        </tr>
                    </thead>
                    <tbody>{neighbours}</tbody>
                </table>
            </div>
        }
    });
    view! {
        <dl id="thread-radio">
            <dt>"State"</dt>
            <dd><Badge text tone /></dd>
            <dt>"Radio"</dt>
            <dd class="value">{words::or_unknown(radio.device.as_deref())}</dd>
            {running}
        </dl>
        {reason}
        {neighbours}
    }
}

/// What is around the radio: what it hears and the border routers on the local network.
fn survey_view(survey: Survey) -> impl IntoView {
    let heard = match survey.heard {
        None => view! { <p class="muted">"The service does not say what the radio hears."</p> }
            .into_any(),
        Some(heard) if heard.is_empty() => {
            view! { <p class="muted">"The radio hears no other network."</p> }.into_any()
        }
        Some(heard) => {
            let rows = heard
                .into_iter()
                .map(|heard| {
                    view! {
                        <tr>
                            <td>{words::number(heard.channel)}</td>
                            <td class="value">{words::or_unknown(heard.pan_id.as_deref())}</td>
                            <td>{words::signal(heard.rssi)}</td>
                        </tr>
                    }
                })
                .collect_view();
            view! {
                <div class="scroll">
                    <table id="heard">
                        <thead>
                            <tr><th>"Channel"</th><th>"PAN id"</th><th>"Signal"</th></tr>
                        </thead>
                        <tbody>{rows}</tbody>
                    </table>
                </div>
            }
            .into_any()
        }
    };
    view! {
        <h4>"What is around"</h4>
        <p class="hint">{words::LOOK_FIRST}</p>
        <h5>"Networks the radio hears (Thread or Zigbee)"</h5>
        {heard}
        <h5>"Border routers on the local network"</h5>
        {routers_view(survey.border_routers)}
    }
}

/// What the new network is called and its channel; what comes of it is asked about next.
#[component]
fn PlanForm(desk: RwSignal<Desk>, idle: Signal<bool>) -> impl IntoView {
    let network_name = NodeRef::<Input>::new();
    let name = NodeRef::<Input>::new();
    let channel = NodeRef::<Select>::new();
    let submit = move |event: ev::SubmitEvent| {
        event.prevent_default();
        let (Some(network_name), Some(name), Some(channel)) = (
            network_name.get_untracked(),
            name.get_untracked(),
            channel.get_untracked(),
        ) else {
            return;
        };
        let plan = Plan::new(
            &network_name.value(),
            &name.value(),
            channel.value().parse().ok(),
        );
        desk.update(|desk| desk.plan(plan));
    };
    let channels = CHANNELS
        .map(|channel| view! { <option value=channel.to_string()>{channel}</option> })
        .collect_view();
    view! {
        <h4>"The new network"</h4>
        <form class="fields" autocomplete="off" on:submit=submit>
            <label for="plan-network-name">"Network name"</label>
            <input
                node_ref=network_name
                id="plan-network-name"
                type="text"
                autocomplete="off"
                maxlength="16"
                placeholder=DEFAULT_NETWORK_NAME
            />
            <label for="plan-name">"Name in this controller (the network name without one)"</label>
            <input node_ref=name id="plan-name" type="text" autocomplete="off" maxlength="32" />
            <label for="plan-channel">"Channel"</label>
            <select node_ref=channel id="plan-channel">
                <option value="">"The radio chooses"</option>
                {channels}
            </select>
            <div class="actions">
                <button type="submit" disabled=move || !idle.get()>"Continue"</button>
                <button type="button" on:click=move |_| desk.update(Desk::stop)>
                    "Form none"
                </button>
            </div>
        </form>
    }
}
