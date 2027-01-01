//! The updates of the service itself: what runs, why it takes no updates, what it is offered
//! and by whom, the update in progress, how the last one ended, and what can be done about it.
//!
//! What is known and in which words is decided in `matter-rs-ui-core` ([`OwnUpdates`]). An
//! update restarts the service under this page: the card keeps what it knows meanwhile and
//! goes on asking.

use std::time::Duration;

use leptos::html::Select;
use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::Request;
use matter_rs_ui_core::controller::{
    ALLOW_MINUTES, DEFAULT_ALLOW_MINUTES, Ecosystems, OwnAction, OwnAnswer, OwnQuestion, OwnState,
    OwnUpdates, ServiceUpdate, fabric_name, words,
};
use matter_rs_ui_core::text::{Tone, utc, visible};

use super::controller::note;
use super::{Badge, REFRESH};
use crate::session::Session;

/// How often the state is asked for while something is going on.
const FOLLOW: Duration = Duration::from_secs(1);

/// The card.
#[component]
pub(super) fn OwnUpdatesView() -> impl IntoView {
    let session = expect_context::<Session>();
    let updates = RwSignal::new(OwnUpdates::default());
    let busy = RwSignal::new(false);
    let has_token = Memo::new(move |_| session.token.with(Option::is_some));
    let load = move || {
        let mut number = 0;
        updates.update_untracked(|updates| number = updates.ask());
        spawn_local(async move {
            let answer = session.call(Request::own_updates()).await;
            // The page may have been left meanwhile.
            let _ = updates.try_update(|updates| updates.answered(number, answer));
        });
    };
    Effect::new(move |_| {
        session.token.track();
        if has_token.get() {
            load();
        } else {
            updates.update(OwnUpdates::forget);
        }
    });
    // Asked every few seconds, and every second while something is going on; not at all while
    // the service waits for the right token.
    let waited = StoredValue::new(Duration::ZERO);
    let timer = set_interval_with_handle(
        move || {
            waited.update_value(|waited| *waited += FOLLOW);
            let following = updates.try_with_untracked(OwnUpdates::is_following) == Some(true);
            // What a build has does not change while it runs.
            let without = updates
                .try_with_untracked(|updates| matches!(updates.state(), Some(OwnState::NotBuilt)));
            if without != Some(true)
                && (following || waited.get_value() >= REFRESH)
                && has_token.get_untracked()
                && !session.token_wanted.get_untracked()
            {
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

    let state = Memo::new(move |_| updates.with(|updates| updates.state().cloned()));
    let confirming = Memo::new(move |_| updates.with(|updates| updates.confirming().cloned()));
    let notice = Memo::new(move |_| updates.with(|updates| updates.notice().cloned()));
    let silence = Memo::new(move |_| updates.with(OwnUpdates::silence));
    // One request at a time, and none to a service that does not answer.
    let blocked = Memo::new(move |_| busy.get() || silence.with(Option::is_some));
    let before = Memo::new(move |_| updates.with(|updates| updates.before().cloned()));
    let service = move |what: fn(&ServiceUpdate) -> bool| {
        Memo::new(move |_| {
            state.with(|state| matches!(state, Some(OwnState::Known(service)) if what(service)))
        })
    };
    let takes_updates = service(|service| service.enabled == Some(true));
    let confirmed_here = service(|service| {
        service.enabled == Some(true) && service.is_confirmed_here() && !service.is_running()
    });

    // The names of the ecosystems, read when the page has others to name.
    let ecosystems = RwSignal::new(None::<Ecosystems>);
    let named = Memo::new(move |_| {
        state.with(|state| match state {
            Some(OwnState::Known(service)) => (
                service.fabrics(),
                service.offer.as_ref().and_then(|offer| offer.seen),
            ),
            _ => (Vec::new(), None),
        })
    });
    Effect::new(move |_| {
        if named.with(|(fabrics, _)| fabrics.is_empty()) {
            return;
        }
        spawn_local(async move {
            // Without the list the fabrics are named by their numbers.
            let list = session.call(Request::fabrics()).await.ok();
            let _ = ecosystems.try_set(list);
        });
    });

    // The state is read again after each.
    let act = move |action: OwnAction, request: Request| {
        busy.set(true);
        updates.update(OwnUpdates::asking);
        spawn_local(async move {
            let answer = session.call::<OwnAnswer>(request).await;
            if updates
                .try_update(|updates| updates.acted(action, &answer))
                .is_some()
            {
                busy.set(false);
                load();
            }
        });
    };
    let confirmed = move |_| {
        let mut request = None;
        updates.update(|updates| request = updates.confirmed());
        if let Some((action, request)) = request {
            act(action, request);
        }
    };
    let ask = Callback::new(move |()| updates.update(OwnUpdates::confirm_install));
    let cancel = Callback::new(move |()| act(OwnAction::Cancel, Request::cancel_own_update()));
    let minutes = NodeRef::<Select>::new();
    let allow = move |_| {
        let chosen = minutes
            .get_untracked()
            .and_then(|minutes| minutes.value().parse().ok());
        if let Some(chosen) = chosen {
            updates.update(|updates| updates.confirm_allow(chosen));
        }
    };

    view! {
        <section id="own-updates">
            <h3>"Updates of matter-rs"</h3>
            <div aria-live="polite">
                {move || silence.get().map(|text| note((text.to_owned(), Tone::Warning)))}
                {move || before.get().map(|before| view! {
                    <p class="notice good">
                        "Another version of matter-rs runs now; before it was "
                        {words::version(Some(&before))}
                        ". Load this page again in the browser to get the pages of that version."
                    </p>
                })}
                {move || notice.get().map(note)}
            </div>
            {move || confirming.get().map(|question| {
                let (yes, no) = match question {
                    OwnQuestion::Install { .. } => ("Install the update", "Do not install it"),
                    OwnQuestion::Allow { .. } => ("Allow it", "Do not allow it"),
                };
                view! {
                    <div class="notice warning" role="group" aria-label="Update of matter-rs">
                        {question_view(&question, ecosystems)}
                        <div class="actions">
                            <button
                                type="button"
                                class="attention"
                                disabled=move || blocked.get()
                                on:click=confirmed
                            >
                                {yes}
                            </button>
                            <button
                                type="button"
                                on:click=move |_| updates.update(OwnUpdates::keep)
                            >
                                {no}
                            </button>
                        </div>
                    </div>
                }
            })}
            {move || match state.get() {
                _ if !has_token.get() => {
                    view! { <p class="muted">{words::OWN_NEEDS_TOKEN}</p> }.into_any()
                }
                None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
                Some(OwnState::NotBuilt) => {
                    view! { <p class="muted">{words::OWN_NOT_BUILT}</p> }.into_any()
                }
                Some(OwnState::Failed(failure)) => {
                    note((words::own_failure(&failure), Tone::Bad)).into_any()
                }
                Some(OwnState::Known(service)) => {
                    state_view(&service, ecosystems, blocked, confirming, ask, cancel).into_any()
                }
            }}
            <Show when=move || takes_updates.get()>
                <div class="actions">
                    <button
                        type="button"
                        disabled=move || blocked.get()
                        on:click=move |_| act(OwnAction::Check, Request::check_own_updates())
                    >
                        "Ask for updates now"
                    </button>
                    <Show when=move || busy.get()>
                        <span class="muted">"Waiting for the service…"</span>
                    </Show>
                </div>
            </Show>
            <Show when=move || confirmed_here.get()>
                <div class="actions">
                    <label for="own-updates-minutes">"Install what is offered, for"</label>
                    <select node_ref=minutes id="own-updates-minutes">
                        {ALLOW_MINUTES
                            .map(|minutes| view! {
                                <option
                                    value=minutes.to_string()
                                    selected=minutes == DEFAULT_ALLOW_MINUTES
                                >
                                    {words::minutes_text(minutes)}
                                </option>
                            })
                            .collect_view()}
                    </select>
                    <button
                        type="button"
                        disabled=move || blocked.get() || confirming.with(Option::is_some)
                        on:click=allow
                    >
                        "Allow…"
                    </button>
                </div>
            </Show>
        </section>
    }
}

/// What the user is asked, above the answers.
fn question_view(
    question: &OwnQuestion,
    ecosystems: RwSignal<Option<Ecosystems>>,
) -> impl IntoView + use<> {
    let (ask, warning, origin) = match question {
        OwnQuestion::Install { offer, .. } => (
            "Install this update of matter-rs?",
            words::OWN_WARNING,
            offer.provider.as_ref().and_then(|by| by.fabric_index),
        ),
        OwnQuestion::Allow { .. } => (
            "Install an update of matter-rs without asking again?",
            words::OWN_ALLOW_WARNING,
            None,
        ),
    };
    let question = question.clone();
    view! {
        <p>{ask}</p>
        <dl>
            {move || {
                let origin = ecosystems.with(|list| fabric_name(origin, list.as_ref()));
                words::own_facts(&question, origin)
                    .into_iter()
                    .map(|(name, fact)| view! {
                        <dt>{name}</dt>
                        <dd class="value">{fact}</dd>
                    })
                    .collect_view()
            }}
        </dl>
        <p>{warning}</p>
    }
}

/// What the service says about its updates.
fn state_view(
    service: &ServiceUpdate,
    ecosystems: RwSignal<Option<Ecosystems>>,
    blocked: Memo<bool>,
    confirming: Memo<Option<OwnQuestion>>,
    ask: Callback<()>,
    cancel: Callback<()>,
) -> impl IntoView + use<> {
    let (text, tone) = words::own_state(service);
    let name = move |fabric: Option<u64>| {
        move || ecosystems.with(|list| fabric_name(fabric, list.as_ref()))
    };
    let offer = service.offer.as_ref().map(|offer| {
        let by = name(offer.provider.as_ref().and_then(|by| by.fabric_index));
        let seen = offer.seen.map(|time| {
            view! {
                <dt>"Offered since"</dt>
                <dd>{utc(time)}</dd>
            }
        });
        view! {
            <dt>"Offered version"</dt>
            <dd class="value">{words::version(Some(&offer.version))}</dd>
            <dt>"Offered by"</dt>
            <dd class="value">{by}</dd>
            {seen}
        }
    });
    let providers = service
        .providers
        .as_ref()
        .filter(|providers| !providers.is_empty())
        .map(|providers| {
            let rows = providers
                .iter()
                .map(|provider| view! { <div>{name(provider.fabric_index)}</div> })
                .collect_view();
            view! {
                <dt>"Asked for updates"</dt>
                <dd class="value">{rows}</dd>
            }
        });
    let allowed = service.allowed_until.map(|until| {
        view! {
            <dt>"Installs what is offered"</dt>
            <dd>"until " {utc(until)}</dd>
        }
    });
    let last = service.last.as_ref().map(|last| {
        let (text, tone) = words::own_ended(last);
        view! {
            <dt>"Last update"</dt>
            <dd><p class=format!("notice {}", tone.class())>{text}</p></dd>
        }
    });
    let off = words::own_off(service).map(|text| view! { <p>{text}</p> });
    let explained = words::own_explained(service).map(|text| view! { <p class="hint">{text}</p> });
    let problem = service
        .helper_problem
        .as_deref()
        .filter(|_| service.enabled == Some(true))
        .map(|problem| note((visible(problem), Tone::Warning)));
    let running = service.is_running().then(|| {
        let progress = service.percent().map(|percent| {
            view! {
                <progress
                    max="100"
                    value=percent.to_string()
                    aria-label="Progress of the download"
                >
                </progress>
            }
        });
        view! {
            <div class="notice" role="group" aria-label="Update in progress">
                <p>{words::own_progress(service)}</p>
                {progress}
            </div>
        }
    });
    let install = (service.offer.is_some() && service.is_confirmed_here() && !service.is_running())
        .then(|| {
            view! {
                <button
                    type="button"
                    class="attention"
                    disabled=move || blocked.get() || confirming.with(Option::is_some)
                    on:click=move |_| ask.run(())
                >
                    "Install this update…"
                </button>
            }
        });
    let end = service.is_cancellable().then(|| {
        let label = words::own_cancel(service);
        view! {
            <button
                type="button"
                disabled=move || blocked.get()
                on:click=move |_| cancel.run(())
            >
                {label}
            </button>
        }
    });
    let actions = (install.is_some() || end.is_some())
        .then(|| view! { <div class="actions">{install}{end}</div> });
    view! {
        <dl>
            <dt>"Installed"</dt>
            <dd class="value">{words::version(service.installed.as_ref())}</dd>
            <dt>"Updates"</dt>
            <dd><Badge text tone /></dd>
            {offer}
            {allowed}
            {providers}
            {last}
        </dl>
        {off}
        {explained}
        {problem}
        {running}
        {actions}
    }
}
