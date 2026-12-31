//! The ecosystems the bridge is paired with, and taking it out of one.
//!
//! Part of the pairing page. What is known and in which words is decided in
//! `matter-rs-ui-core` ([`Paired`]).

use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::Request;
use matter_rs_ui_core::controller::words;
use matter_rs_ui_core::pairing::{
    ECOSYSTEMS_ABOUT, Ecosystem, Ecosystems, LIST_NEEDS_TOKEN, NO_ECOSYSTEM, Paired,
    ecosystem_refusal,
};
use matter_rs_ui_core::text::Tone;
use serde::de::IgnoredAny;

use super::controller::note;
use crate::session::Session;

/// The id of the section, which the page scrolls to.
pub(super) const SECTION: &str = "ecosystems";

/// The list. `count` is how many ecosystems the service says there are: when it changes, the
/// list is read again. `on_change` is told when one was removed.
#[component]
pub(super) fn EcosystemsView(count: Memo<Option<u64>>, on_change: Callback<()>) -> impl IntoView {
    let session = expect_context::<Session>();
    let paired = RwSignal::new(Paired::default());
    let busy = RwSignal::new(false);
    let has_token = Memo::new(move |_| session.token.with(Option::is_some));
    let load = move || {
        let mut number = 0;
        paired.update_untracked(|paired| number = paired.ask());
        spawn_local(async move {
            let answer = session.call(Request::fabrics()).await;
            // The page may have been left meanwhile.
            let _ = paired.try_update(|paired| paired.answered(number, answer));
        });
    };
    Effect::new(move |_| {
        session.token.track();
        count.track();
        if has_token.get() {
            load();
        } else {
            paired.update(Paired::forget);
        }
    });
    let remove = move |_| {
        let mut request = None;
        paired.update(|paired| request = paired.confirmed());
        let Some(request) = request else {
            return;
        };
        busy.set(true);
        spawn_local(async move {
            let answer = session.call::<IgnoredAny>(request).await;
            if paired.try_update(|paired| paired.removed(answer)).is_some() {
                load();
                on_change.run(());
                busy.set(false);
            }
        });
    };

    let list = Memo::new(move |_| paired.with(|paired| paired.list().cloned()));
    let confirming = Memo::new(move |_| {
        paired.with(|paired| paired.confirming().cloned().zip(paired.meaning()))
    });
    let notice = Memo::new(move |_| paired.with(|paired| paired.notice().cloned()));

    view! {
        <section id=SECTION>
            <h3>"Ecosystems"</h3>
            <p>{ECOSYSTEMS_ABOUT}</p>
            {move || notice.get().map(note)}
            {move || confirming.get().map(|(ecosystem, meaning)| view! {
                <div class="notice warning" role="group" aria-label="Leave an ecosystem">
                    <p>"Take the bridge out of this ecosystem?"</p>
                    <dl>
                        {ecosystem
                            .facts()
                            .map(|(name, fact)| view! {
                                <dt>{name}</dt>
                                <dd class="value">{fact}</dd>
                            })
                            .collect_view()}
                    </dl>
                    <p>{meaning}</p>
                    <div class="actions">
                        <button type="button" class="attention" on:click=remove>
                            "Remove from the ecosystem"
                        </button>
                        <button type="button" on:click=move |_| paired.update(Paired::keep)>
                            "Keep it"
                        </button>
                    </div>
                </div>
            })}
            {move || match list.get() {
                _ if !has_token.get() => {
                    view! { <p class="muted">{LIST_NEEDS_TOKEN}</p> }.into_any()
                }
                None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
                Some(Err(failure)) => {
                    note((ecosystem_refusal(&failure), Tone::Bad)).into_any()
                }
                Some(Ok(Ecosystems { fabrics: None })) => {
                    view! { <p class="muted">"The service does not list the ecosystems."</p> }
                        .into_any()
                }
                Some(Ok(Ecosystems { fabrics: Some(entries) })) if entries.is_empty() => {
                    view! { <p class="muted">{NO_ECOSYSTEM}</p> }.into_any()
                }
                Some(Ok(Ecosystems { fabrics: Some(entries) })) => {
                    let rows = entries
                        .into_iter()
                        .map(|ecosystem| row(ecosystem, paired, busy))
                        .collect_view();
                    view! {
                        <div class="scroll">
                            <table>
                                <thead>
                                    <tr>
                                        <th>"Vendor"</th>
                                        <th>"Label"</th>
                                        <th>"Fabric id"</th>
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
        </section>
    }
}

fn row(ecosystem: Ecosystem, paired: RwSignal<Paired>, busy: RwSignal<bool>) -> impl IntoView {
    let action = if ecosystem.ours == Some(true) {
        view! { <span class="badge good">"this service's own controller"</span> }.into_any()
    } else if ecosystem.removal().is_some() {
        let entry = ecosystem.clone();
        view! {
            <button
                type="button"
                class="attention"
                disabled=move || busy.get()
                aria-label=format!("Remove from {}", ecosystem.vendor())
                on:click=move |_| paired.update(|paired| paired.confirm(entry.clone()))
            >
                "Remove"
            </button>
        }
        .into_any()
    } else {
        view! { <span class="muted">"cannot be removed now"</span> }.into_any()
    };
    view! {
        <tr>
            <td class="whole">{ecosystem.vendor()}</td>
            <td class="label value">{ecosystem.label()}</td>
            <td class="whole value">{words::or_unknown(ecosystem.fabric_id.as_deref())}</td>
            <td class="whole">{action}</td>
        </tr>
    }
}
