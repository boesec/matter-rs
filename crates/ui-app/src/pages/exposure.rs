//! How a node is shown to the outside: its topic name, MQTT, and the parts that are bridged
//! on.
//!
//! Part of the page of a node. What counts as a change, what is asked before it is sent and
//! in which words is decided in `matter-rs-ui-core` ([`Outside`]).

use leptos::ev;
use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::Request;
use matter_rs_ui_core::controller::{
    Choice, ExposedPart, NotExposed, Outside, Question, Switch, words,
};

use super::controller::{note, refusal};
use super::{Badge, REFRESH};
use crate::session::Session;

/// The settings of a node that say how it is shown to the outside. `leaving` is set while the
/// node is being removed: that the service does not know it any more is then no news.
#[component]
pub(super) fn ExposureView(
    node: u64,
    has_token: Memo<bool>,
    changed: RwSignal<u32>,
    leaving: RwSignal<bool>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let form = RwSignal::new(Outside::default());
    let busy = RwSignal::new(false);
    let load = move || {
        let mut number = 0;
        form.update_untracked(|form| number = form.ask());
        spawn_local(async move {
            let answer = session.call(Request::exposure(node)).await;
            form.update(|form| form.answered(number, answer));
        });
    };
    Effect::new(move |_| {
        session.token.track();
        changed.track();
        if has_token.get() {
            load();
        }
    });
    let timer = set_interval_with_handle(
        move || {
            if has_token.get_untracked() && !session.token_wanted.get_untracked() {
                load();
            }
        },
        REFRESH,
    );
    on_cleanup(move || {
        if let Ok(timer) = timer {
            timer.clear();
        }
    });

    // Reads the settings, and sends the change if the user need not be asked (again).
    let save = move || {
        let mut number = None;
        form.update(|form| number = form.save());
        let Some(number) = number else {
            return;
        };
        busy.set(true);
        spawn_local(async move {
            let answer = session.call(Request::exposure(node)).await;
            // Nothing is sent any more when the page was left meanwhile.
            let request = form
                .try_update(|form| form.read_before_saving(node, number, answer))
                .flatten();
            if let Some(request) = request {
                let answer = session.call(request).await;
                form.update(|form| form.saved(answer));
                // Everything about the node is read again, the settings too.
                changed.update(|changed| *changed += 1);
            }
            busy.set(false);
        });
    };
    let submit = move |event: ev::SubmitEvent| {
        event.prevent_default();
        save();
    };

    // Each part is drawn again only when it changes, so that the focus stays where it is.
    let known = Memo::new(move |_| form.with(|form| form.current().is_some()));
    let failure = Memo::new(move |_| form.with(|form| form.failure().cloned()));
    let notice = Memo::new(move |_| form.with(|form| form.notice().cloned()));
    let asking = Memo::new(move |_| form.with(|form| form.asking().cloned()));

    view! {
        <h4>"Shown to the outside"</h4>
        <Show when=move || has_token.get()>
            {move || failure.get().filter(|_| !leaving.get()).map(|failure| {
                let (mut text, tone) = refusal(&failure);
                if known.get() {
                    text.push(' ');
                    text.push_str(words::LAST_ANSWER);
                }
                note((text, tone))
            })}
            <Show when=move || !known.get() && failure.with(Option::is_none)>
                <p class="muted">"Asking the service…"</p>
            </Show>
            <Show when=move || known.get()>
                <form class="outside" on:submit=submit>
                    <MqttView form busy />
                    <PartsView form busy />
                    <div class="actions">
                        <button
                            type="submit"
                            disabled=move || {
                                busy.get() || asking.with(Option::is_some)
                                    || !form.with(Outside::is_changed)
                            }
                        >
                            "Save"
                        </button>
                        <button
                            type="button"
                            disabled=move || busy.get() || !form.with(Outside::is_changed)
                            on:click=move |_| form.update(Outside::discard)
                        >
                            "Take the changes back"
                        </button>
                        <Show when=move || busy.get()>
                            <span class="muted">"Waiting for the service…"</span>
                        </Show>
                    </div>
                </form>
            </Show>
            {move || notice.get().map(note)}
            {move || asking.get().map(|question| {
                question_view(node, &question, Callback::new(move |()| save()), form)
            })}
        </Show>
    }
}

/// What is asked before the settings are saved.
fn question_view(
    node: u64,
    question: &Question,
    save: Callback<()>,
    form: RwSignal<Outside>,
) -> impl IntoView + use<> {
    let consequences = words::exposure_question(question)
        .into_iter()
        .map(|(sentence, facts)| {
            let facts = (!facts.is_empty()).then(|| {
                let facts = facts
                    .into_iter()
                    .map(|(name, fact)| {
                        view! {
                            <dt>{name}</dt>
                            <dd class="value">{fact}</dd>
                        }
                    })
                    .collect_view();
                view! { <dl>{facts}</dl> }
            });
            view! {
                <p>{sentence}</p>
                {facts}
            }
        })
        .collect_view();
    view! {
        <div class="notice warning" role="group" aria-label="Save the settings">
            <p>{format!("Save these settings of node {node}?")}</p>
            {consequences}
            <div class="actions">
                <button type="button" class="attention" on:click=move |_| save.run(())>
                    "Save the settings"
                </button>
                <button type="button" on:click=move |_| form.update(Outside::keep)>
                    "Do not save"
                </button>
            </div>
        </div>
    }
}

/// The settings for MQTT.
#[component]
fn MqttView(form: RwSignal<Outside>, busy: RwSignal<bool>) -> impl IntoView {
    let topic = Memo::new(move |_| {
        form.with(|form| words::topic(form.current().and_then(|current| current.topic.as_deref())))
    });
    let typed = Memo::new(move |_| form.with(|form| form.typed_topic().to_owned()));
    view! {
        <p>
            "Topic name: "
            <span class="value">{move || topic.get()}</span>
        </p>
        <div class="actions">
            <label for="node-topic">"New topic name"</label>
            <input
                id="node-topic"
                type="text"
                autocomplete="off"
                spellcheck="false"
                placeholder="empty: stays"
                prop:value=move || typed.get()
                disabled=move || busy.get()
                on:input=move |event| {
                    let text = event_target_value(&event);
                    form.update(|form| form.type_topic(&text));
                }
            />
        </div>
        <p class="hint">
            "The name of the node in MQTT topics, one level of up to 64 bytes: \
             <adapter>/status/nodes/<topic name>/… and <adapter>/set/nodes/<topic name>/…"
        </p>
        <SwitchView
            form
            busy
            switch=Switch::Mirrored
            text="Show on MQTT"
            hint="Switched off, the topics of the node are deleted from the broker."
        />
        <SwitchView
            form
            busy
            switch=Switch::Set
            text="Allow commands over MQTT"
            hint="Whether set messages for the node are carried out. Parts that are bridged on \
                  take the commands of the ecosystems either way."
        />
    }
}

/// A setting that is on or off, with what it does.
#[component]
fn SwitchView(
    form: RwSignal<Outside>,
    busy: RwSignal<bool>,
    switch: Switch,
    text: &'static str,
    hint: &'static str,
) -> impl IntoView {
    let on = Memo::new(move |_| form.with(|form| form.switch(switch)));
    view! {
        <label class="check">
            <input
                type="checkbox"
                prop:checked=move || on.get() == Some(true)
                disabled=move || busy.get() || on.get().is_none()
                on:change=move |event| {
                    let on = event_target_checked(&event);
                    form.update(|form| form.turn(switch, on));
                }
            />
            <span>
                {text}
                {move || on.get().is_none().then(|| format!(" ({})", words::UNKNOWN))}
            </span>
        </label>
        <p class="hint">{hint}</p>
    }
}

/// The parts of the node, which of them are bridged on, and the endpoints that are none.
#[component]
fn PartsView(form: RwSignal<Outside>, busy: RwSignal<bool>) -> impl IntoView {
    let current = move |read: fn(&matter_rs_ui_core::controller::Exposure) -> bool| {
        Memo::new(move |_| form.with(|form| form.current().is_some_and(read)))
    };
    let own = current(|current| current.own_node == Some(true));
    let has_parts = current(|current| {
        current
            .parts
            .as_ref()
            .is_some_and(|parts| !parts.is_empty())
    });
    let parts = Memo::new(move |_| {
        form.with(|form| form.current().and_then(|current| current.parts.clone()))
    });
    let others = Memo::new(move |_| {
        form.with(|form| {
            let current = form.current();
            current
                .map(|current| current.not_exposed.clone())
                .unwrap_or_default()
        })
    });
    let without_part = Memo::new(move |_| {
        form.with(|form| {
            let current = form.current()?;
            words::without_part(&current.without_part())
        })
    });
    let without_room =
        Memo::new(move |_| form.with(|form| words::without_room(&form.current()?.without_room())));
    let choice = Memo::new(move |_| form.with(Outside::choice));
    let choices = [
        (Choice::Nothing, "No part"),
        (Choice::All, "All parts, also those the device gets later"),
        (Choice::Single, "Single parts"),
    ]
    .map(|(value, text)| {
        view! {
            <label class="check">
                <input
                    type="radio"
                    name="bridged-on"
                    prop:checked=move || choice.get() == Some(value)
                    disabled=move || {
                        busy.get() || choice.get().is_none()
                            || (value == Choice::Single && !has_parts.get())
                    }
                    on:change=move |_| form.update(|form| form.choose(value))
                />
                <span>{text}</span>
            </label>
        }
    })
    .collect_view();
    view! {
        <fieldset>
            <legend>"Bridged on to the ecosystems this service is paired with"</legend>
            {move || own.get().then(|| view! { <p class="notice">{words::OWN_NODE}</p> })}
            {choices}
            {move || choice.get().is_none().then(|| view! {
                <p class="muted">"The service does not say what is bridged on."</p>
            })}
        </fieldset>
        {move || {
            without_room.get().map(|text| view! { <p class="notice warning">{text}</p> })
        }}
        {move || without_part.get().map(|text| view! { <p class="hint">{text}</p> })}
        {move || match parts.get() {
            None => {
                view! { <p class="muted">"The service does not list the parts."</p> }.into_any()
            }
            Some(parts) if parts.is_empty() => {
                view! {
                    <p class="muted">
                        "No part of the device is known that could be bridged on."
                    </p>
                }
                    .into_any()
            }
            Some(parts) => {
                let rows = parts
                    .into_iter()
                    .map(|part| part_row(part, form, busy))
                    .collect_view();
                view! {
                    <div class="scroll">
                        <table>
                            <thead>
                                <tr>
                                    <th>"Bridge on"</th>
                                    <th>"Endpoint"</th>
                                    <th>"Kind"</th>
                                    <th>"Label"</th>
                                    <th>"Now"</th>
                                </tr>
                            </thead>
                            <tbody>{rows}</tbody>
                        </table>
                    </div>
                }
                    .into_any()
            }
        }}
        {move || {
            let others = others.get();
            (!others.is_empty()).then(|| others_view(others))
        }}
    }
}

fn part_row(part: ExposedPart, form: RwSignal<Outside>, busy: RwSignal<bool>) -> impl IntoView {
    let tick = part.endpoint.map(|endpoint| {
        view! {
            <input
                type="checkbox"
                aria-label=format!("Bridge endpoint {endpoint} on")
                prop:checked=move || form.with(|form| form.is_ticked(endpoint))
                disabled=move || {
                    busy.get() || form.with(Outside::choice) != Some(Choice::Single)
                }
                on:change=move |event| {
                    let on = event_target_checked(&event);
                    form.update(|form| form.tick(endpoint, on));
                }
            />
        }
    });
    let endpoint = words::number(part.endpoint);
    let kind = words::or_unknown(part.kind.as_deref());
    let label = words::quoted(part.label.as_deref());
    let state = Memo::new(move |_| {
        form.with(|form| {
            let bridged = form.current().and_then(|current| current.bridged.as_ref());
            let chosen = bridged
                .zip(part.endpoint)
                .map(|(bridged, endpoint)| bridged.contains(endpoint));
            words::part_state(&part, chosen)
        })
    });
    view! {
        <tr>
            <td>{tick}</td>
            <td>{endpoint}</td>
            <td class="whole">{kind}</td>
            <td class="label value">{label}</td>
            <td class="whole">
                {move || {
                    let (text, tone) = state.get();
                    view! { <Badge text tone /> }
                }}
            </td>
        </tr>
    }
}

fn others_view(others: Vec<NotExposed>) -> impl IntoView {
    let rows = others
        .into_iter()
        .map(|other| {
            view! {
                <tr>
                    <td>{words::number(other.endpoint)}</td>
                    <td>{words::device_types(&other)}</td>
                    <td>{words::or_unknown(other.reason.as_deref())}</td>
                </tr>
            }
        })
        .collect_view();
    view! {
        <p class="hint">"Endpoints that are no part and cannot be bridged on:"</p>
        <div class="scroll">
            <table>
                <thead>
                    <tr><th>"Endpoint"</th><th>"Device types"</th><th>"Reason"</th></tr>
                </thead>
                <tbody>{rows}</tbody>
            </table>
        </div>
    }
}
