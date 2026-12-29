//! The controller page: the state of the controller, its nodes, and what can be done with
//! them: finding, commissioning, labelling, sharing and removing devices.
//!
//! What is shown and in which words is decided in `matter-rs-ui-core`; so is how a
//! commissioning is followed ([`Board`]). The pairing code of a device is read from its field
//! when it is sent, and the field is emptied at once: no signal of the page ever holds it. The
//! same goes for the name and the password of a Wi-Fi network.

use std::collections::BTreeSet;
use std::time::Duration;

use leptos::ev;
use leptos::html::{Input, Select};
use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{DeviceCode, Failure, Request};
use matter_rs_ui_core::controller::{
    Attribute, Board, Commissioning, Controller, Discovery, Endpoint, JoinNetwork, NewNode,
    NodeDetail, NodeSummary, NodeUpdates, Nodes, Over, Presence, Removal, words,
};
use matter_rs_ui_core::text::{Tone, utc, visible};

use super::exposure::ExposureView;
use super::radios::{BluetoothView, PlaceField, Radios, ThreadView, place, take};
use super::sharing::{AdminsView, WindowView};
use super::updates::{CheckAllView, FirmwareView, firmware_cell};
use super::{Badge, Loaded, REFRESH, keep_current};
use crate::session::Session;

/// How often the state is asked for while a commissioning runs.
const FOLLOW: Duration = Duration::from_secs(1);

/// What an action ended with: the words and their tone.
type Outcome = RwSignal<Option<(String, Tone)>>;

/// The controller page. On a service without a controller it says so.
#[component]
pub(crate) fn ControllerPage() -> impl IntoView {
    let presence = expect_context::<RwSignal<Presence>>();
    // Drawn again only when the answer changes, so that what was typed stays.
    let presence = Memo::new(move |_| presence.get());
    view! {
        <h2>"Controller"</h2>
        {move || match presence.get() {
            Presence::Asking => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
            Presence::Unknown(failure) => note(refusal(&failure)).into_any(),
            Presence::Bridge => {
                view! { <p class="notice">{words::BRIDGE_MODE}</p> }.into_any()
            }
            Presence::Controller => view! { <ControllerView /> }.into_any(),
        }}
    }
}

/// Why the service refused something, with what to do about it.
pub(super) fn refusal(failure: &Failure) -> (String, Tone) {
    (words::failure(failure), Tone::Bad)
}

pub(super) fn note((text, tone): (String, Tone)) -> impl IntoView {
    view! { <p class=format!("notice {}", tone.class())>{text}</p> }
}

#[component]
fn ControllerView() -> impl IntoView {
    let session = expect_context::<Session>();
    let presence = expect_context::<RwSignal<Presence>>();
    let board = RwSignal::new(Board::default());
    let load = move || {
        let mut number = 0;
        board.update_untracked(|board| number = board.ask());
        spawn_local(async move {
            let answer = session.call(Request::controller()).await;
            // The service was restarted as a bridge: the page and its entry go.
            if matches!(&answer, Err(failure) if failure.is_not_controller_mode()) {
                presence.set(Presence::Bridge);
            }
            board.update(|board| board.answered(number, answer));
        });
    };
    // Counts what may have changed the nodes: the state and the list are asked for again.
    let changed = RwSignal::new(0_u32);
    Effect::new(move |_| {
        session.token.track();
        changed.track();
        load();
    });
    // Asked every few seconds, and every second while a commissioning runs.
    let waited = StoredValue::new(Duration::ZERO);
    let timer = set_interval_with_handle(
        move || {
            waited.update_value(|waited| *waited += FOLLOW);
            let due = waited.get_value() >= REFRESH || board.with_untracked(Board::is_following);
            if due && !session.token_wanted.get_untracked() {
                waited.set_value(Duration::ZERO);
                load();
            }
        },
        FOLLOW,
    );
    on_cleanup(move || {
        if let Ok(timer) = timer {
            timer.clear();
        }
    });

    let controller = Memo::new(move |_| board.with(|board| board.controller().cloned()));
    let failure = Memo::new(move |_| board.with(|board| board.failure().cloned()));
    let operable = Memo::new(move |_| board.with(Board::is_operable));
    let has_token = Memo::new(move |_| session.token.with(Option::is_some));
    let radios = Radios::follow(session, board, has_token);
    let on_change = Callback::new(move |()| load());
    let selected = RwSignal::new(None::<u64>);
    // How the last removal ended: said above the list, to which the page then goes back.
    let removed: Outcome = RwSignal::new(None);
    // How a commissioning ended may be a new node.
    let commissioning_state = Memo::new(move |_| {
        board.with(|board| {
            board
                .commissioning()
                .map(|commissioning| (commissioning.id, commissioning.state.clone()))
        })
    });
    Effect::new(move |before: Option<()>| {
        commissioning_state.track();
        if before.is_some() {
            changed.update(|changed| *changed += 1);
        }
    });
    let removals = Memo::new(move |_| {
        controller.with(|controller| {
            controller
                .as_ref()
                .map(|controller| controller.removals.clone())
                .unwrap_or_default()
        })
    });

    view! {
        {move || failure.get().map(|failure| {
            let (mut text, tone) = refusal(&failure);
            if controller.with(Option::is_some) {
                text.push(' ');
                text.push_str(words::LAST_ANSWER);
            }
            note((text, tone))
        })}
        {move || match (controller.get(), failure.with(Option::is_some)) {
            (Some(controller), _) => state_view(&controller).into_any(),
            (None, true) => ().into_any(),
            (None, false) => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
        }}
        <Show when=move || controller.with(Option::is_some) && !has_token.get()>
            <p class="notice">{words::TOKEN_NEEDED}</p>
        </Show>
        <Show when=move || operable.get()>
            {move || match selected.get() {
                None => view! { <NodesView changed selected removed has_token /> }.into_any(),
                Some(node) => {
                    view! { <NodeView node changed selected removed has_token /> }.into_any()
                }
            }}
            <CommissionView board radios has_token on_change />
            <DiscoverView radios has_token />
        </Show>
        // Lending a radio and the Thread networks do not need the fabric of the controller.
        <Show when=move || controller.with(Option::is_some)>
            <BluetoothView board radios has_token on_change />
            <ThreadView radios has_token on_change />
        </Show>
        {move || {
            let removals = removals.get();
            (!removals.is_empty()).then(|| removals_view(removals))
        }}
    }
}

fn state_view(controller: &Controller) -> impl IntoView + use<> {
    let (state, tone) = words::controller_state(controller.state.as_deref());
    let reason = controller.reason.clone().map(|reason| {
        view! {
            <dt>"Reason"</dt>
            <dd>{visible(&reason)}</dd>
        }
    });
    let bridge = (controller.state.as_deref() == Some("failed"))
        .then(|| view! { <p class="muted">"The service runs on as a bridge."</p> });
    let fabric = controller
        .fabric
        .as_ref()
        .and_then(|fabric| fabric.fabric_id.clone());
    let problems = words::problems(controller)
        .into_iter()
        .map(|problem| note((problem, Tone::Warning)))
        .collect_view();
    view! {
        <section>
            <h3>"State"</h3>
            <dl>
                <dt>"State"</dt>
                <dd><Badge text=state tone /></dd>
                {reason}
                <dt>"Nodes"</dt>
                <dd>{words::capacity(controller)}</dd>
                <dt>"Fabric id"</dt>
                <dd>{words::or_unknown(fabric.as_deref())}</dd>
                <dt>"Trust roots"</dt>
                <dd>{words::trust_roots(controller)}</dd>
                <dt>"Accepted attestation findings"</dt>
                <dd>{words::accepted_findings(controller)}</dd>
            </dl>
            {bridge}
            {problems}
        </section>
    }
}

/// The list of nodes.
#[component]
fn NodesView(
    changed: RwSignal<u32>,
    selected: RwSignal<Option<u64>>,
    removed: Outcome,
    has_token: Memo<bool>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let nodes: Loaded<Nodes> = RwSignal::new(None);
    keep_current(session, nodes, move || {
        changed.track();
        Request::controller_nodes()
    });
    let shown = Memo::new(move |_| nodes.get());
    // The firmware is served with the token only. The cells have it by themselves, so that a
    // progress does not draw the list again.
    let updates: Loaded<NodeUpdates> = RwSignal::new(None);
    let load = move || {
        if has_token.get_untracked() {
            spawn_local(async move {
                let answer = session.call(Request::updates()).await;
                updates.set(Some(answer));
            });
        } else {
            updates.set(None);
        }
    };
    Effect::new(move |_| {
        session.token.track();
        has_token.track();
        changed.track();
        load();
    });
    let timer = set_interval_with_handle(load, REFRESH);
    on_cleanup(move || {
        if let Ok(timer) = timer {
            timer.clear();
        }
    });
    let updates_shown = Memo::new(move |_| updates.get());

    view! {
        <section>
            <h3>"Nodes"</h3>
            {move || removed.get().map(note)}
            {move || match shown.get() {
                None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
                Some(Err(failure)) => note(refusal(&failure)).into_any(),
                Some(Ok(Nodes { nodes: None })) => {
                    view! { <p class="muted">"The service does not list its nodes."</p> }
                        .into_any()
                }
                Some(Ok(Nodes { nodes: Some(nodes) })) if nodes.is_empty() => {
                    view! { <p class="muted">"The controller has no nodes."</p> }.into_any()
                }
                Some(Ok(Nodes { nodes: Some(nodes) })) => {
                    let rows = nodes
                        .into_iter()
                        .map(|node| node_row(node, selected, removed, has_token, updates_shown))
                        .collect_view();
                    view! {
                        <div class="scroll">
                            <table>
                                <thead>
                                    <tr>
                                        <th>"Node"</th>
                                        <th>"Label"</th>
                                        <th>"State"</th>
                                        <th>"Known values"</th>
                                        <th>"Endpoints"</th>
                                        <th>"Attributes"</th>
                                        <th>"Firmware"</th>
                                        <th></th>
                                    </tr>
                                </thead>
                                <tbody>{rows}</tbody>
                            </table>
                        </div>
                        <CheckAllView updates has_token />
                    }
                        .into_any()
                }
            }}
        </section>
    }
}

fn node_row(
    node: NodeSummary,
    selected: RwSignal<Option<u64>>,
    removed: Outcome,
    has_token: Memo<bool>,
    updates: Memo<Option<Result<NodeUpdates, Failure>>>,
) -> impl IntoView {
    let id = node.node;
    let (state, state_tone) = words::node_state(node.state.as_deref());
    let (freshness, freshness_tone) = words::freshness(node.freshness.as_deref());
    let show = node.node.map(|id| {
        view! {
            <button
                type="button"
                disabled=move || !has_token.get()
                aria-label=format!("Show {}", words::node_name(Some(id), node.label.as_deref()))
                on:click=move |_| {
                    removed.set(None);
                    selected.set(Some(id));
                }
            >
                "Show"
            </button>
        }
    });
    view! {
        <tr>
            <td>{words::number(node.node)}</td>
            <td class="label">{label_view(node.label)}</td>
            <td class="whole"><Badge text=state tone=state_tone /></td>
            <td class="whole"><Badge text=freshness tone=freshness_tone /></td>
            <td>{words::number(node.endpoints)}</td>
            <td>{words::number(node.attributes)}</td>
            <td class="whole">{move || updates.with(|updates| firmware_cell(id, updates.as_ref()))}</td>
            <td>{show}</td>
        </tr>
    }
}

fn label_view(label: Option<String>) -> AnyView {
    match label {
        Some(label) => visible(&label).into_any(),
        None => view! { <span class="muted">"none"</span> }.into_any(),
    }
}

/// One node: its structure with the last values, and its label and removal.
#[component]
fn NodeView(
    node: u64,
    changed: RwSignal<u32>,
    selected: RwSignal<Option<u64>>,
    removed: Outcome,
    has_token: Memo<bool>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let detail: Loaded<NodeDetail> = RwSignal::new(None);
    keep_current(session, detail, move || {
        changed.track();
        Request::controller_node(node)
    });
    // Drawn again only when something changed, and with the same clusters unfolded.
    let shown = Memo::new(move |_| detail.get());
    let unfolded = RwSignal::new(BTreeSet::<String>::new());
    let label = Memo::new(move |_| {
        detail.with(|detail| match detail {
            Some(Ok(detail)) => detail.label.clone(),
            _ => None,
        })
    });

    let field = NodeRef::<Input>::new();
    let busy = RwSignal::new(false);
    let asking = RwSignal::new(false);
    let outcome: Outcome = RwSignal::new(None);
    // Counts what may have changed the administrators of the device.
    let shared = RwSignal::new(0_u32);
    let idle = move || !busy.get() && has_token.get();
    let set_label = move |text: String| {
        busy.set(true);
        outcome.set(None);
        spawn_local(async move {
            let answer = session
                .call::<NodeSummary>(Request::label_node(node, &text))
                .await;
            outcome.set(Some(match answer {
                Ok(_) => {
                    if let Some(field) = field.try_get_untracked().flatten() {
                        field.set_value("");
                    }
                    let done = if text.trim().is_empty() {
                        "The label was cleared."
                    } else {
                        "The label was set."
                    };
                    (String::from(done), Tone::Good)
                }
                Err(failure) => refusal(&failure),
            }));
            changed.update(|changed| *changed += 1);
            busy.set(false);
        });
    };
    let submit_label = move |event: ev::SubmitEvent| {
        event.prevent_default();
        if let Some(field) = field.get_untracked() {
            let text = field.value();
            // An empty field is no wish to clear the label: that has a button of its own.
            if !text.trim().is_empty() {
                set_label(text);
            }
        }
    };
    let remove = move |_| {
        busy.set(true);
        asking.set(false);
        outcome.set(None);
        spawn_local(async move {
            let answer = session.call::<Removal>(Request::remove_node(node)).await;
            match answer {
                Ok(removal) => {
                    removed.set(Some(words::removal(&removal)));
                    // Unless the user went to another node meanwhile.
                    selected.update(|selected| {
                        if *selected == Some(node) {
                            *selected = None;
                        }
                    });
                }
                Err(failure) => outcome.set(Some(refusal(&failure))),
            }
            changed.update(|changed| *changed += 1);
            busy.set(false);
        });
    };

    view! {
        <section>
            <h3>{format!("Node {node}")}</h3>
            <div class="actions">
                <button type="button" on:click=move |_| selected.set(None)>
                    "Back to the nodes"
                </button>
            </div>
            {move || outcome.get().map(note)}
            <Show when=move || busy.get()>
                <p class="muted">"Waiting for the service…"</p>
            </Show>
            <form class="actions" on:submit=submit_label>
                <input
                    node_ref=field
                    type="text"
                    autocomplete="off"
                    maxlength="64"
                    placeholder="new label"
                    aria-label="New label of the node"
                />
                <button type="submit" disabled=move || !idle()>"Set the label"</button>
                <button
                    type="button"
                    disabled=move || !(idle() && label.with(Option::is_some))
                    on:click=move |_| set_label(String::new())
                >
                    "Clear the label"
                </button>
                <button
                    type="button"
                    class="attention"
                    disabled=move || !idle() || asking.get()
                    on:click=move |_| asking.set(true)
                >
                    "Remove the node"
                </button>
            </form>
            <Show when=move || asking.get()>
                <div class="notice warning" role="group" aria-label="Remove the node">
                    <p>{move || words::removal_question(Some(node), label.get().as_deref())}</p>
                    <div class="actions">
                        <button type="button" class="attention" on:click=remove>
                            "Remove"
                        </button>
                        <button type="button" on:click=move |_| asking.set(false)>
                            "Keep it"
                        </button>
                    </div>
                </div>
            </Show>
            <FirmwareView node has_token />
            <ExposureView node has_token changed leaving=busy />
            <WindowView node has_token changed=shared />
            <AdminsView node has_token changed=shared />
            <h4>"What the device reported"</h4>
            {move || match shown.get() {
                None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
                // While the node is being removed the service may not know it any more.
                Some(Err(_)) if busy.get() => ().into_any(),
                Some(Err(failure)) => note(refusal(&failure)).into_any(),
                Some(Ok(detail)) => detail_view(detail, unfolded).into_any(),
            }}
        </section>
    }
}

fn detail_view(detail: NodeDetail, unfolded: RwSignal<BTreeSet<String>>) -> impl IntoView {
    let (state, state_tone) = words::node_state(detail.state.as_deref());
    let (freshness, freshness_tone) = words::freshness(detail.freshness.as_deref());
    let endpoints = match detail.endpoints {
        None => {
            view! { <p class="muted">"The service does not list its endpoints."</p> }.into_any()
        }
        Some(endpoints) if endpoints.is_empty() => {
            view! { <p class="muted">"The structure of the device is not known yet."</p> }
                .into_any()
        }
        Some(endpoints) => endpoints
            .into_iter()
            .map(|endpoint| endpoint_view(endpoint, unfolded))
            .collect_view()
            .into_any(),
    };
    let unplaced = detail
        .unplaced
        .into_iter()
        .map(|group| {
            let title = format!(
                "Endpoint {}, cluster {} (not in the structure yet)",
                words::number(group.endpoint),
                words::id(group.cluster)
            );
            cluster_view(title.clone(), title, None, group.attributes, unfolded)
        })
        .collect_view();
    view! {
        <dl>
            <dt>"Label"</dt>
            <dd>{label_view(detail.label)}</dd>
            <dt>"State"</dt>
            <dd><Badge text=state tone=state_tone /></dd>
            <dt>"Known values"</dt>
            <dd><Badge text=freshness tone=freshness_tone /></dd>
        </dl>
        {endpoints}
        {unplaced}
    }
}

fn endpoint_view(endpoint: Endpoint, unfolded: RwSignal<BTreeSet<String>>) -> impl IntoView {
    let id = words::number(endpoint.endpoint);
    let types = if endpoint.device_types.is_empty() {
        String::from("none")
    } else {
        endpoint
            .device_types
            .iter()
            .map(|kind| {
                format!(
                    "{} (revision {})",
                    words::id(kind.id),
                    words::number(kind.revision)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let parts = (!endpoint.parts.is_empty()).then(|| {
        let parts: Vec<String> = endpoint.parts.iter().map(u64::to_string).collect();
        view! { <p class="hint">{format!("Endpoints that are its parts: {}", parts.join(", "))}</p> }
    });
    let clusters = endpoint
        .clusters
        .into_iter()
        .map(|cluster| {
            let hint = format!(
                "revision {}, feature map {}",
                words::number(cluster.revision),
                words::id(cluster.feature_map)
            );
            cluster_view(
                format!("{id}/{}", words::id(cluster.cluster)),
                format!("Cluster {}", words::id(cluster.cluster)),
                Some(hint),
                cluster.attributes,
                unfolded,
            )
        })
        .collect_view();
    view! {
        <h4>{format!("Endpoint {id}")}</h4>
        <p class="hint">{format!("Device types: {types}")}</p>
        {parts}
        {clusters}
    }
}

/// The attributes of a cluster, folded until they are opened. `id` names the cluster among
/// the unfolded ones.
fn cluster_view(
    id: String,
    title: String,
    hint: Option<String>,
    attributes: Vec<Attribute>,
    unfolded: RwSignal<BTreeSet<String>>,
) -> impl IntoView {
    let open = unfolded.with_untracked(|unfolded| unfolded.contains(&id));
    let count = attributes.len();
    let rows = attributes
        .into_iter()
        .map(|attribute| {
            let value = match words::value(attribute.value.as_ref()) {
                Some(value) => view! { <span class="value">{value}</span> }.into_any(),
                None => view! { <span class="muted">"not reported"</span> }.into_any(),
            };
            view! {
                <tr>
                    <td>{words::id(attribute.attribute)}</td>
                    <td>{value}</td>
                </tr>
            }
        })
        .collect_view();
    let toggled = move |event: ev::Event| {
        let is_open = event_target::<web_sys::HtmlDetailsElement>(&event).open();
        unfolded.update_untracked(|unfolded| {
            if is_open {
                unfolded.insert(id.clone());
            } else {
                unfolded.remove(&id);
            }
        });
    };
    view! {
        <details class="entry cluster" open=open on:toggle=toggled>
            <summary>
                <span class="entry-id">{title}</span>
                <span class="muted">
                    {format!("{count} attribute{}", if count == 1 { "" } else { "s" })}
                </span>
            </summary>
            {hint.map(|hint| view! { <p class="hint">{hint}</p> })}
            <table>
                <thead>
                    <tr><th>"Attribute"</th><th>"Last value"</th></tr>
                </thead>
                <tbody>{rows}</tbody>
            </table>
        </details>
    }
}

/// Takes the answer to starting or cancelling a commissioning. It may come after the page was
/// left: the signals are gone then, which setting them does not mind, and so is the callback,
/// which `run` would panic about.
fn commissioning_answered(
    answer: Result<Commissioning, Failure>,
    board: RwSignal<Board>,
    outcome: Outcome,
    on_change: Callback<()>,
    busy: RwSignal<bool>,
) {
    match answer {
        Ok(commissioning) => {
            board.update(|board| board.commissioning_answered(commissioning));
        }
        Err(failure) => outcome.set(Some(refusal(&failure))),
    }
    let _ = on_change.try_run(());
    busy.set(false);
}

/// Commissioning a device: the form, and the commissioning that runs or ended last.
#[component]
fn CommissionView(
    board: RwSignal<Board>,
    radios: Radios,
    has_token: Memo<bool>,
    on_change: Callback<()>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let code = NodeRef::<Input>::new();
    let label = NodeRef::<Input>::new();
    let bridge_all = NodeRef::<Input>::new();
    let mirrored = NodeRef::<Input>::new();
    let set = NodeRef::<Input>::new();
    let over = RwSignal::new(Over::Both);
    let network = NetworkField::new();
    let ticked = |field: NodeRef<Input>| field.get_untracked().map(|field| field.checked());
    let busy = RwSignal::new(false);
    let outcome: Outcome = RwSignal::new(None);
    let following = Memo::new(move |_| board.with(Board::is_following));
    let lost = Memo::new(move |_| board.with(Board::is_lost));
    let commissioning = Memo::new(move |_| board.with(|board| board.commissioning().cloned()));

    let started = move |answer| commissioning_answered(answer, board, outcome, on_change, busy);
    let submit = move |event: ev::SubmitEvent| {
        event.prevent_default();
        let (Some(code), Some(label)) = (code.get_untracked(), label.get_untracked()) else {
            return;
        };
        let (Some(bridge_all), Some(mirrored), Some(set)) =
            (ticked(bridge_all), ticked(mirrored), ticked(set))
        else {
            return;
        };
        // Looked at before the code is taken, so that a missing name costs nothing typed.
        let over = untrack(|| place(radios, over));
        let joins = over.is_some_and(|over| over != Over::Network);
        if joins && network.is_unnamed_wifi() {
            outcome.set(Some((String::from(words::WIFI_WITHOUT_NAME), Tone::Bad)));
            return;
        }
        let typed = DeviceCode::new(&code.value());
        code.set_value("");
        let Some(typed) = typed else {
            let missing = String::from("Enter the pairing code of the device.");
            outcome.set(Some((missing, Tone::Bad)));
            return;
        };
        let shown = NewNode {
            mirrored,
            set,
            bridge_all,
        };
        let joined = if joins {
            network.take()
        } else {
            JoinNetwork::Unnamed
        };
        let request = Request::commission(&typed, &label.value(), shown, over, &joined);
        label.set_value("");
        outcome.set(None);
        busy.set(true);
        spawn_local(async move { started(session.call(request).await) });
    };
    let usual = NewNode::default();
    let cancel = move |id: u64| {
        outcome.set(None);
        busy.set(true);
        spawn_local(async move {
            started(session.call(Request::cancel_commissioning(id)).await);
        });
    };

    view! {
        <section>
            <h3>"Commission a device"</h3>
            <Show when=move || !following.get()>
                <form class="fields" autocomplete="off" on:submit=submit>
                    <label for="device-code">"Pairing code of the device"</label>
                    <input
                        node_ref=code
                        id="device-code"
                        type="password"
                        autocomplete="off"
                        spellcheck="false"
                    />
                    <label for="device-label">"Label (optional)"</label>
                    <input
                        node_ref=label
                        id="device-label"
                        type="text"
                        autocomplete="off"
                        maxlength="64"
                    />
                    <PlaceField id="commission-over" radios chosen=over />
                    <Show when=move || place(radios, over).is_some_and(|over| over != Over::Network)>
                        <NetworkView network radios />
                    </Show>
                    <label class="check">
                        <input node_ref=bridge_all type="checkbox" checked=usual.bridge_all />
                        <span>"Bridge all parts on to the ecosystems"</span>
                    </label>
                    <label class="check">
                        <input node_ref=mirrored type="checkbox" checked=usual.mirrored />
                        <span>"Show on MQTT"</span>
                    </label>
                    <label class="check">
                        <input node_ref=set type="checkbox" checked=usual.set />
                        <span>"Allow commands over MQTT"</span>
                    </label>
                    <button type="submit" disabled=move || busy.get() || !has_token.get()>
                        "Commission"
                    </button>
                </form>
                <p class="hint">
                    "The 11 or 21 digits of the manual code, or the text of the QR code \
                     (MT:…). The field is emptied when the code is sent, and the page keeps no \
                     copy. How the device is shown to the outside can be changed later on the \
                     page of the node."
                </p>
            </Show>
            {move || outcome.get().map(note)}
            {move || lost.get().then(|| note((String::from(words::COMMISSIONING_LOST), Tone::Warning)))}
            {move || commissioning.get().map(|commissioning| {
                let id = commissioning.id.filter(|_| commissioning.is_running());
                view! {
                    {progress_view(&commissioning)}
                    {id.map(|id| view! {
                        <div class="actions">
                            <button
                                type="button"
                                disabled=move || busy.get() || !has_token.get()
                                on:click=move |_| cancel(id)
                            >
                                "Cancel the commissioning"
                            </button>
                        </div>
                    })}
                }
            })}
        </section>
    }
}

/// The choice of the network a device that is reached over Bluetooth is to join.
#[derive(Clone, Copy)]
struct NetworkField {
    /// The value of the choice: empty for what the service has, [`WIFI`], or [`THREAD`] with
    /// the name of a network behind it.
    chosen: RwSignal<String>,
    ssid: NodeRef<Input>,
    password: NodeRef<Input>,
}

/// The value of the choice of a Wi-Fi network.
const WIFI: &str = "wifi";

/// What the value of the choice of a Thread network starts with.
const THREAD: &str = "thread:";

impl NetworkField {
    fn new() -> Self {
        Self {
            chosen: RwSignal::new(String::new()),
            ssid: NodeRef::new(),
            password: NodeRef::new(),
        }
    }

    /// Whether a Wi-Fi network was chosen and its name is missing.
    fn is_unnamed_wifi(self) -> bool {
        self.chosen.with_untracked(|chosen| chosen == WIFI)
            && self
                .ssid
                .get_untracked()
                .is_none_or(|ssid| ssid.value().is_empty())
    }

    /// The network that was chosen. The fields of a Wi-Fi network are emptied.
    fn take(self) -> JoinNetwork {
        let chosen = self.chosen.get_untracked();
        if let Some(name) = chosen.strip_prefix(THREAD) {
            return JoinNetwork::Thread(name.to_owned());
        }
        match (take(self.ssid), take(self.password)) {
            (Some(ssid), Some(password)) if chosen == WIFI => JoinNetwork::Wifi { ssid, password },
            _ => JoinNetwork::Unnamed,
        }
    }
}

#[component]
fn NetworkView(network: NetworkField, radios: Radios) -> impl IntoView {
    let chosen = network.chosen;
    let threads = radios.joinable();
    let usual = Memo::new(move |_| {
        radios.bluetooth.with(|bluetooth| {
            radios
                .thread
                .with(|thread| words::usual_network(bluetooth.as_ref(), thread.as_ref()))
        })
    });
    // A Thread network that was chosen may be removed meanwhile.
    Effect::new(move |_| {
        let known = threads.get();
        chosen.update(|chosen| {
            let gone = chosen
                .strip_prefix(THREAD)
                .is_some_and(|name| !known.iter().any(|known| known == name));
            if gone {
                chosen.clear();
            }
        });
    });
    let options = move || {
        let is_chosen = |value: &str| chosen.with_untracked(|chosen| chosen == value);
        let threads = threads
            .get()
            .into_iter()
            .map(|name| {
                let value = format!("{THREAD}{name}");
                let selected = is_chosen(&value);
                view! {
                    <option value=value selected=selected>
                        {format!("The Thread network {}", words::quoted(Some(&name)))}
                    </option>
                }
            })
            .collect_view();
        view! {
            <option value="" selected=is_chosen("")>{usual.get()}</option>
            <option value=WIFI selected=is_chosen(WIFI)>{words::NAMED_WIFI}</option>
            {threads}
        }
    };
    view! {
        <label for="device-network">"Network a device found over Bluetooth is to join"</label>
        <select
            id="device-network"
            on:change=move |event| chosen.set(event_target_value(&event))
        >
            {options}
        </select>
        <Show when=move || chosen.with(|chosen| chosen == WIFI)>
            <label for="wifi-ssid">"Name of the Wi-Fi network"</label>
            <input
                node_ref=network.ssid
                id="wifi-ssid"
                type="text"
                autocomplete="off"
                spellcheck="false"
                maxlength="32"
            />
            <label for="wifi-password">"Password of the Wi-Fi network"</label>
            <input
                node_ref=network.password
                id="wifi-password"
                type="password"
                autocomplete="off"
                spellcheck="false"
                maxlength="64"
            />
            <p class="hint">
                "Leave the password empty for an open network. Both are used for this device \
                 only: the fields are emptied when they are sent, and the page keeps no copy."
            </p>
        </Show>
    }
}

fn progress_view(commissioning: &Commissioning) -> impl IntoView + use<> {
    let running = commissioning.is_running();
    let (state, state_tone) = words::commissioning_state(commissioning.state.as_deref());
    let last = commissioning.steps.len().saturating_sub(1);
    let steps = commissioning
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            view! { <li class:current=running && index == last>{visible(words::step(step))}</li> }
        })
        .collect_view();
    let findings = (!commissioning.findings.is_empty()).then(|| {
        let rows = commissioning
            .findings
            .iter()
            .map(|finding| {
                let (text, tone) = match finding.accepted {
                    Some(true) => ("accepted", Tone::Warning),
                    Some(false) => ("not accepted", Tone::Bad),
                    None => (words::UNKNOWN, Tone::Neutral),
                };
                view! {
                    <tr>
                        <td class="whole">{words::or_unknown(finding.kind.as_deref())}</td>
                        <td class="whole"><Badge text tone /></td>
                        <td>{words::or_unknown(finding.detail.as_deref())}</td>
                    </tr>
                }
            })
            .collect_view();
        view! {
            <h4>"Attestation findings"</h4>
            <div class="scroll">
                <table>
                    <thead>
                        <tr><th>"Finding"</th><th>"Configuration"</th><th>"Detail"</th></tr>
                    </thead>
                    <tbody>{rows}</tbody>
                </table>
            </div>
        }
    });
    view! {
        <h4>
            {if running { "Commissioning " } else { "Last commissioning " }}
            <Badge text=state tone=state_tone />
        </h4>
        {note(words::commissioning(commissioning))}
        <ol class="steps">{steps}</ol>
        {findings}
    }
}

/// Finding the devices that announce themselves as commissionable.
#[component]
fn DiscoverView(radios: Radios, has_token: Memo<bool>) -> impl IntoView {
    let session = expect_context::<Session>();
    let window = NodeRef::<Select>::new();
    let busy = RwSignal::new(false);
    let over = RwSignal::new(Over::Both);
    // The devices, or that there are none in the words that hold for this search.
    let found = RwSignal::new(None::<Result<(Discovery, String), Failure>>);
    let discover = move |event: ev::SubmitEvent| {
        event.prevent_default();
        let Some(window) = window.get_untracked() else {
            return;
        };
        // The usual time has no number: how long that is the service decides.
        let seconds = window.value().parse().ok();
        let over = untrack(|| place(radios, over));
        busy.set(true);
        found.set(None);
        spawn_local(async move {
            let answer = session
                .call::<Discovery>(Request::discover(seconds, over))
                .await;
            // Not if the page was left meanwhile.
            if let Some(bluetooth) = radios.bluetooth.try_get_untracked() {
                found.set(Some(answer.map(|found| {
                    let none = words::nothing_found(&found, over, bluetooth.as_ref());
                    (found, none)
                })));
            }
            busy.set(false);
        });
    };
    view! {
        <section>
            <h3>"Find devices"</h3>
            <form class="actions" on:submit=discover>
                <PlaceField id="discover-over" radios chosen=over />
                <label for="discover-window">"Listen for"</label>
                <select node_ref=window id="discover-window">
                    <option value="">"the usual time"</option>
                    <option value="5">"5 seconds"</option>
                    <option value="15">"15 seconds"</option>
                    <option value="60">"60 seconds"</option>
                </select>
                <button type="submit" disabled=move || busy.get() || !has_token.get()>
                    "Find devices in pairing mode"
                </button>
            </form>
            <Show when=move || busy.get()>
                <p class="muted">"Listening for devices…"</p>
            </Show>
            {move || found.get().map(|found| match found {
                Err(failure) => note(refusal(&failure)).into_any(),
                Ok((found, none)) => discovery_view(found, none),
            })}
        </section>
    }
}

fn discovery_view(found: Discovery, none: String) -> AnyView {
    let missed = words::not_searched(&found);
    let devices = match found.devices {
        None => {
            return view! { <p class="muted">"The service does not list what it found."</p> }
                .into_any();
        }
        Some(devices) if devices.is_empty() => {
            return view! { <p class="muted">{none}</p> }.into_any();
        }
        Some(devices) => devices,
    };
    let rows = devices
        .into_iter()
        .map(|device| {
            let name = device.device_name.or(device.instance_name);
            let addresses = match device.medium.as_deref() {
                _ if !device.addresses.is_empty() => visible(&device.addresses.join(", ")),
                Some("bluetooth") => String::from("on no network yet"),
                _ => String::from(words::UNKNOWN),
            };
            view! {
                <tr>
                    <td>{words::or_unknown(name.as_deref())}</td>
                    <td>{words::medium(device.medium.as_deref())}</td>
                    <td>{words::number(device.discriminator)}</td>
                    <td>{words::id(device.vendor_id)}</td>
                    <td>{words::id(device.product_id)}</td>
                    <td>{words::id(device.device_type)}</td>
                    <td class="value">{addresses}</td>
                </tr>
            }
        })
        .collect_view();
    view! {
        {missed.map(|missed| view! { <p class="muted">{missed}</p> })}
        <div class="scroll">
            <table>
                <thead>
                    <tr>
                        <th>"Device"</th>
                        <th>"Found over"</th>
                        <th>"Discriminator"</th>
                        <th>"Vendor id"</th>
                        <th>"Product id"</th>
                        <th>"Device type"</th>
                        <th>"Addresses"</th>
                    </tr>
                </thead>
                <tbody>{rows}</tbody>
            </table>
        </div>
    }
    .into_any()
}

fn removals_view(removals: Vec<Removal>) -> impl IntoView {
    let rows = removals
        .into_iter()
        .rev()
        .map(|removal| {
            let (text, tone) = words::removal(&removal);
            let tone = if tone == Tone::Warning { "warning" } else { "" };
            let time = removal
                .time
                .map_or_else(|| String::from(words::UNKNOWN), utc);
            view! { <li class=tone><span class="muted">{time}</span> " " {text}</li> }
        })
        .collect_view();
    view! {
        <section>
            <h3>"Removed nodes"</h3>
            <ul class="diagnostics">{rows}</ul>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use leptos::prelude::*;
    use matter_rs_ui_core::api::Failure;
    use matter_rs_ui_core::controller::{Board, Commissioning};

    use super::commissioning_answered;

    #[test]
    fn an_answer_that_comes_after_the_page_was_left_does_no_harm() {
        let asked = Arc::new(AtomicU32::new(0));
        let count = Arc::clone(&asked);
        let owner = Owner::new();
        let (board, outcome, on_change, busy) = owner.with(|| {
            (
                RwSignal::new(Board::default()),
                RwSignal::new(None),
                Callback::new(move |()| {
                    count.fetch_add(1, Ordering::Relaxed);
                }),
                RwSignal::new(true),
            )
        });
        let answer = |answer| commissioning_answered(answer, board, outcome, on_change, busy);
        // While the page is there, the state is asked for again and the form is free.
        answer(Ok(Commissioning::default()));
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        assert!(!busy.get_untracked());

        owner.cleanup();
        assert!(busy.is_disposed(), "the page was not left");
        answer(Ok(Commissioning::default()));
        answer(Err(Failure::unreachable("down")));
        assert_eq!(asked.load(Ordering::Relaxed), 1);
    }
}
