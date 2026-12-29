//! The firmware of a node: what the device runs, the update found for it, installing it after
//! a confirmation, its progress, and how the last one ended.
//!
//! What is known and in which words is decided in `matter-rs-ui-core` ([`Firmware`]). The
//! request for an installation names the version the user confirmed, so the service refuses it
//! when something else was found meanwhile.

use std::time::Duration;

use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{Failure, Request};
use matter_rs_ui_core::controller::{Firmware, NodeUpdate, NodeUpdates, Offer, words};
use matter_rs_ui_core::text::{utc, visible};

use super::controller::{note, refusal};
use super::{Badge, Loaded, REFRESH};
use crate::session::Session;

/// How often the state is asked for while an update is in progress.
const FOLLOW: Duration = Duration::from_secs(1);

/// The firmware of a node, with everything that can be done about it.
#[component]
pub(super) fn FirmwareView(node: u64, has_token: Memo<bool>) -> impl IntoView {
    let session = expect_context::<Session>();
    let firmware = RwSignal::new(Firmware::default());
    let busy = RwSignal::new(false);
    let load = move || {
        let mut number = 0;
        firmware.update_untracked(|firmware| number = firmware.ask());
        spawn_local(async move {
            let answer = session.call(Request::update(node)).await;
            firmware.update(|firmware| firmware.answered(number, answer));
        });
    };
    Effect::new(move |_| {
        session.token.track();
        if has_token.get() {
            load();
        }
    });
    // Asked every few seconds, and every second while an update is in progress.
    let waited = StoredValue::new(Duration::ZERO);
    let timer = set_interval_with_handle(
        move || {
            waited.update_value(|waited| *waited += FOLLOW);
            let following = firmware.try_with_untracked(Firmware::is_following) == Some(true);
            if (following || waited.get_value() >= REFRESH) && has_token.get_untracked() {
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

    // One request at a time; `done` is said when it was carried out.
    let act = move |request: Request, done: Option<&'static str>| {
        busy.set(true);
        firmware.update(Firmware::asking);
        spawn_local(async move {
            let answer = session.call::<NodeUpdate>(request).await;
            firmware.update(|firmware| firmware.acted(answer, done));
            busy.set(false);
        });
    };
    let install = move |_| {
        let mut request = None;
        firmware.update(|firmware| request = firmware.confirmed(node));
        if let Some(request) = request {
            act(request, Some(words::UPDATE_BEGUN));
        }
    };
    let ask = Callback::new(move |()| firmware.update(Firmware::confirm));
    let cancel = Callback::new(move |()| act(Request::cancel_update(node), None));

    let state = Memo::new(move |_| firmware.with(|firmware| firmware.state().cloned()));
    let confirming = Memo::new(move |_| firmware.with(|firmware| firmware.confirming().cloned()));
    let notice = Memo::new(move |_| firmware.with(|firmware| firmware.notice().cloned()));

    view! {
        <h4>"Firmware"</h4>
        <p class="hint">{words::UPDATE_HINT}</p>
        {move || notice.get().map(note)}
        {move || confirming.get().map(|offer| view! {
            <div class="notice warning" role="group" aria-label="Install the update">
                <p>"Install this update?"</p>
                {offer_view(node, &offer)}
                <p>{words::UPDATE_WARNING}</p>
                <div class="actions">
                    <button
                        type="button"
                        class="attention"
                        disabled=move || busy.get()
                        on:click=install
                    >
                        "Install the update"
                    </button>
                    <button type="button" on:click=move |_| firmware.update(Firmware::keep)>
                        "Do not install it"
                    </button>
                </div>
            </div>
        })}
        {move || match state.get() {
            _ if !has_token.get() => ().into_any(),
            None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
            Some(Err(failure)) => note(refusal(&failure)).into_any(),
            Some(Ok(state)) => {
                state_view(&state, busy, confirming, ask, cancel).into_any()
            }
        }}
        <div class="actions">
            <button
                type="button"
                disabled=move || busy.get() || !has_token.get()
                on:click=move |_| {
                    act(Request::check_updates(Some(node)), Some(words::UPDATES_CHECKED));
                }
            >
                "Look for updates now"
            </button>
            <Show when=move || busy.get()>
                <span class="muted">"Waiting for the service…"</span>
            </Show>
        </div>
    }
}

fn offer_view(node: u64, offer: &Offer) -> impl IntoView + use<> {
    let facts = words::update_facts(node, offer)
        .map(|(name, fact)| {
            view! {
                <dt>{name}</dt>
                <dd class="value">{fact}</dd>
            }
        })
        .collect_view();
    view! { <dl>{facts}</dl> }
}

/// What is known of the node's firmware.
fn state_view(
    state: &NodeUpdate,
    busy: RwSignal<bool>,
    confirming: Memo<Option<Offer>>,
    ask: Callback<()>,
    cancel: Callback<()>,
) -> impl IntoView + use<> {
    let (text, tone) = words::firmware(state);
    let explained = words::firmware_explained(state).map(|text| view! { <p>{text}</p> });
    let found = state.found.as_ref().map(|found| {
        let notes = found.release_notes.as_deref().map(|address| {
            let link = notes_view(address);
            view! {
                <dt>"Release notes"</dt>
                <dd class="value">{link}</dd>
            }
        });
        view! {
            <dt>"Found"</dt>
            <dd class="value">{words::version(Some(&found.version))}</dd>
            <dt>"Comes from"</dt>
            <dd class="value">
                {words::update_source(found)} ", " {words::size(found.size)}
            </dd>
            {notes}
        }
    });
    let checked = state.checked.map(|time| {
        view! {
            <dt>"Ledger last asked"</dt>
            <dd>{utc(time)}</dd>
        }
    });
    let problem = state.problem.as_deref().map(|problem| {
        view! {
            <p class="notice warning">
                "Not everything could be asked, so there may be more than is shown: "
                {visible(problem)}
            </p>
        }
    });
    let running = state.running.as_ref().map(|running| {
        let progress = running.percent().map(|percent| {
            view! {
                <progress max="100" value=percent.to_string() aria-label="Progress of this step">
                </progress>
            }
        });
        // An update that does not say whether it can be cancelled is offered to be: the service
        // refuses it if not.
        let cancellable = running.cancellable != Some(false);
        view! {
            <div class="notice" role="group" aria-label="Update in progress">
                <p>{words::update_progress(running)}</p>
                {progress}
                <div class="actions">
                    <button
                        type="button"
                        disabled=move || busy.get() || !cancellable
                        on:click=move |_| cancel.run(())
                    >
                        "Cancel the update"
                    </button>
                </div>
            </div>
        }
    });
    let last = state.last.as_ref().map(|last| {
        let (text, tone) = words::update_ended(last);
        view! {
            <dt>"Last update"</dt>
            <dd><p class=format!("notice {}", tone.class())>{text}</p></dd>
        }
    });
    let install = (state.found.is_some() && state.running.is_none()).then(|| {
        view! {
            <div class="actions">
                <button
                    type="button"
                    class="attention"
                    disabled=move || busy.get() || confirming.with(Option::is_some)
                    on:click=move |_| ask.run(())
                >
                    "Install this update…"
                </button>
            </div>
        }
    });
    view! {
        <dl>
            <dt>"Installed"</dt>
            <dd class="value">{words::version(state.installed.as_ref())}</dd>
            <dt>"Updates"</dt>
            <dd><Badge text tone /></dd>
            {found}
            {checked}
            {last}
        </dl>
        {explained}
        {problem}
        {running}
        {install}
    }
}

/// The address of release notes: a link that opens outside of this page and tells the other
/// side nothing about it, or the text of an address that is none.
fn notes_view(address: &str) -> AnyView {
    match words::web_link(address) {
        Some(link) => view! {
            <a href=link.to_owned() target="_blank" rel="noopener noreferrer">
                {link.to_owned()}
            </a>
        }
        .into_any(),
        None => visible(address).into_any(),
    }
}

/// What the list of nodes says about the firmware of `node`.
pub(super) fn firmware_cell(
    node: Option<u64>,
    updates: Option<&Result<NodeUpdates, Failure>>,
) -> AnyView {
    match updates {
        None => ().into_any(),
        Some(Err(_)) => view! { <span class="muted">{words::UNKNOWN}</span> }.into_any(),
        Some(Ok(updates)) => match node.and_then(|node| updates.of(node)) {
            None => view! { <span class="muted">{words::UNKNOWN}</span> }.into_any(),
            Some(entry) => {
                let (text, tone) = words::firmware(entry);
                let installed = words::version(entry.installed.as_ref());
                view! {
                    <span class="value">{installed}</span>
                    " "
                    <Badge text tone />
                }
                .into_any()
            }
        },
    }
}

/// Looks for updates of every node now, below the list of nodes.
#[component]
pub(super) fn CheckAllView(updates: Loaded<NodeUpdates>, has_token: Memo<bool>) -> impl IntoView {
    let session = expect_context::<Session>();
    let busy = RwSignal::new(false);
    let notice = RwSignal::new(None);
    let check = move |_| {
        busy.set(true);
        notice.set(None);
        spawn_local(async move {
            match session.call(Request::check_updates(None)).await {
                Ok(answer) => updates.set(Some(Ok(answer))),
                Err(failure) => notice.set(Some(refusal(&failure))),
            }
            busy.set(false);
        });
    };
    let nowhere = Memo::new(move |_| {
        updates.with(|updates| matches!(updates, Some(Ok(updates)) if updates.is_nowhere()))
    });
    view! {
        <Show when=move || nowhere.get()>
            <p class="hint">{words::UPDATES_NOWHERE}</p>
        </Show>
        {move || notice.get().map(note)}
        <div class="actions">
            <button
                type="button"
                disabled=move || busy.get() || !has_token.get()
                on:click=check
            >
                "Look for firmware updates now"
            </button>
            <Show when=move || busy.get()>
                <span class="muted">"Asking the ledger…"</span>
            </Show>
        </div>
    }
}
