//! Sharing a node with other ecosystems: its commissioning window and its administrators.
//!
//! Part of the page of a node. What is known, for how long a code is shown and in which words
//! is decided in `matter-rs-ui-core` ([`Window`], [`Administrators`]). The code of a window
//! lives in the signal of [`WindowView`] and is dropped with it when the node is left.

use std::time::Duration;

use leptos::ev;
use leptos::html::Select;
use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::Request;
use matter_rs_ui_core::controller::{
    Admin, Administrators, Admins, DEFAULT_WINDOW_MINUTES, WINDOW_MINUTES, Window, words,
};
use serde::de::IgnoredAny;
use web_sys::js_sys::Date;

use super::code_view;
use super::controller::{note, refusal};
use crate::session::Session;

/// How often the time left is counted.
const TICK: Duration = Duration::from_secs(1);

/// The clock of the browser, since the Unix epoch. Not the time since the page was loaded: that
/// one may stand still while the machine sleeps.
fn now() -> Duration {
    Duration::try_from_secs_f64(Date::now() / 1000.0).unwrap_or_default()
}

/// The commissioning window of a node: opening it, its code once, closing it. `changed`
/// counts the windows that were closed: another administrator may have come in through one.
#[component]
pub(super) fn WindowView(
    node: u64,
    has_token: Memo<bool>,
    changed: RwSignal<u32>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let window = RwSignal::new(Window::default());
    let minutes = NodeRef::<Select>::new();
    let busy = RwSignal::new(false);
    let idle = move || !busy.get() && has_token.get();

    let timer = set_interval_with_handle(
        move || {
            // The signal may be gone if the timer fires once more while the page is left.
            if window.try_with_untracked(|window| window.code().is_some()) == Some(true) {
                window.update(|window| window.tick(now()));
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
            window.update(Window::forget);
        }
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
        window.update(Window::asking);
        let sent = now();
        spawn_local(async move {
            let answer = session.call(Request::open_window(node, minutes)).await;
            // Not if the token was forgotten meanwhile.
            if has_token.try_get_untracked() == Some(true) {
                window.update(|window| window.opened(minutes, sent, now(), answer));
            }
            busy.set(false);
        });
    };
    let close = move |_| {
        busy.set(true);
        window.update(Window::asking);
        spawn_local(async move {
            let answer = session
                .call::<IgnoredAny>(Request::close_window(node))
                .await;
            window.update(|window| window.closed(answer));
            changed.update(|changed| *changed += 1);
            busy.set(false);
        });
    };

    // Each part is drawn again only when it changes: the code not with every second.
    let code = Memo::new(move |_| window.with(|window| window.code().cloned()));
    let left = Memo::new(move |_| window.with(Window::seconds_left));
    let may_be_open = Memo::new(move |_| window.with(Window::may_be_open));
    let notice = Memo::new(move |_| window.with(|window| window.notice().cloned()));
    let choices = WINDOW_MINUTES
        .map(|minutes| {
            view! {
                <option
                    value=minutes.to_string()
                    selected=minutes == DEFAULT_WINDOW_MINUTES
                >
                    {format!("{minutes} minutes")}
                </option>
            }
        })
        .collect_view();

    view! {
        <h4>"Share with another ecosystem"</h4>
        <p class="hint">
            "Opens a commissioning window on the device, so that another ecosystem can add it as \
             well. The code is made for this window and shown once: it is gone when the window is \
             closed, when its time is up and when this page is left. Leaving the page does not \
             close the window."
        </p>
        {move || notice.get().map(note)}
        {move || code.get().map(|code| view! {
            {code_view(&code)}
            <p>
                "Time left: "
                <span class="code" role="timer">
                    {move || left.get().map(words::time_left)}
                </span>
            </p>
        })}
        <form class="actions" on:submit=open>
            // Kept while it is hidden, with what was chosen.
            <span class="actions" hidden=move || code.with(Option::is_some)>
                <label for="window-minutes">"Open for"</label>
                <select node_ref=minutes id="window-minutes">{choices}</select>
                <button type="submit" disabled=move || !idle()>"Open a window"</button>
            </span>
            <Show when=move || may_be_open.get()>
                <button type="button" disabled=move || !idle() on:click=close>
                    "Close the window"
                </button>
            </Show>
            <Show when=move || busy.get()>
                <span class="muted">"Waiting for the device…"</span>
            </Show>
        </form>
    }
}

/// The administrators of a node. The list is read from the device when the node is opened,
/// when `changed` changes and on request; not every few seconds, because the device is asked
/// every time.
#[component]
pub(super) fn AdminsView(
    node: u64,
    has_token: Memo<bool>,
    changed: RwSignal<u32>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    let admins = RwSignal::new(Administrators::default());
    let busy = RwSignal::new(false);
    let load = move || {
        let mut number = 0;
        admins.update_untracked(|admins| number = admins.ask());
        spawn_local(async move {
            let answer = session.call(Request::admins(node)).await;
            admins.update(|admins| admins.answered(number, answer));
        });
    };
    Effect::new(move |_| {
        session.token.track();
        changed.track();
        if has_token.get() {
            load();
        }
    });
    let remove = move |_| {
        let mut request = None;
        admins.update(|admins| request = admins.confirmed(node));
        let Some(request) = request else {
            return;
        };
        busy.set(true);
        spawn_local(async move {
            let answer = session.call::<IgnoredAny>(request).await;
            admins.update(|admins| admins.removed(answer));
            // Reads the list again, unless the page was left meanwhile.
            changed.update(|changed| *changed += 1);
            busy.set(false);
        });
    };

    let list = Memo::new(move |_| admins.with(|admins| admins.list().cloned()));
    let confirming = Memo::new(move |_| admins.with(|admins| admins.confirming().cloned()));
    let notice = Memo::new(move |_| admins.with(|admins| admins.notice().cloned()));

    view! {
        <h4>"Administrators of the device"</h4>
        {move || notice.get().map(note)}
        {move || confirming.get().map(|admin| view! {
            <div class="notice warning" role="group" aria-label="Remove an administrator">
                <p>{format!("Remove this administrator from node {node}?")}</p>
                <dl>
                    {words::admin_facts(&admin)
                        .map(|(name, fact)| view! {
                            <dt>{name}</dt>
                            <dd class="value">{fact}</dd>
                        })
                        .collect_view()}
                </dl>
                <p>{words::ADMIN_REMOVAL}</p>
                <div class="actions">
                    <button type="button" class="attention" on:click=remove>
                        "Remove the administrator"
                    </button>
                    <button type="button" on:click=move |_| admins.update(Administrators::keep)>
                        "Keep it"
                    </button>
                </div>
            </div>
        })}
        {move || match list.get() {
            _ if !has_token.get() => ().into_any(),
            None => view! { <p class="muted">"Asking the device…"</p> }.into_any(),
            Some(Err(failure)) => note(refusal(&failure)).into_any(),
            Some(Ok(Admins { admins: None })) => {
                view! { <p class="muted">"The service does not list the administrators."</p> }
                    .into_any()
            }
            Some(Ok(Admins { admins: Some(entries) })) => {
                let rows = entries
                    .into_iter()
                    .map(|admin| admin_row(node, admin, admins, busy))
                    .collect_view();
                view! {
                    <div class="scroll">
                        <table>
                            <thead>
                                <tr>
                                    <th>"Index"</th>
                                    <th>"Vendor id"</th>
                                    <th>"Fabric id"</th>
                                    <th>"Label"</th>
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
        <div class="actions">
            <button
                type="button"
                disabled=move || busy.get() || !has_token.get()
                on:click=move |_| load()
            >
                "Read the list again"
            </button>
        </div>
    }
}

fn admin_row(
    node: u64,
    admin: Admin,
    admins: RwSignal<Administrators>,
    busy: RwSignal<bool>,
) -> impl IntoView {
    let action = if admin.ours == Some(true) {
        view! { <span class="badge good">"this controller"</span> }.into_any()
    } else if admin.removal(node).is_some() {
        let entry = admin.clone();
        view! {
            <button
                type="button"
                class="attention"
                disabled=move || busy.get()
                aria-label=format!("Remove administrator {}", words::number(admin.fabric_index))
                on:click=move |_| admins.update(|admins| admins.confirm(entry.clone()))
            >
                "Remove"
            </button>
        }
        .into_any()
    } else {
        view! { <span class="muted">"the device does not say its ids"</span> }.into_any()
    };
    view! {
        <tr>
            <td>{words::number(admin.fabric_index)}</td>
            <td class="whole">{words::vendor(admin.vendor_id)}</td>
            <td class="whole value">{words::or_unknown(admin.fabric_id.as_deref())}</td>
            <td class="label value">{words::quoted(admin.label.as_deref())}</td>
            <td class="whole">{action}</td>
        </tr>
    }
}
