//! The pages of the application and what they share.

mod config;
mod devices;
mod pairing;
mod status;

use std::time::Duration;

use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{Diagnostic, Failure, Request};
use matter_rs_ui_core::text::Tone;
use serde::de::DeserializeOwned;

pub(crate) use config::ConfigPage;
pub(crate) use devices::DevicesPage;
pub(crate) use pairing::PairingPage;
pub(crate) use status::StatusPage;

use crate::session::Session;

/// How often a page that shows the state of the service asks for it again.
const REFRESH: Duration = Duration::from_secs(5);

/// What a page shows of something it asked the service for: nothing yet, the answer, or why
/// there is none.
type Loaded<T> = RwSignal<Option<Result<T, Failure>>>;

/// Keeps `target` current with the answer to `request`: asks once now, again whenever the
/// token changes, and every few seconds while the page is shown. While the service waits for
/// the token nothing is asked, so that a page left open does not fill the service's log with
/// refusals.
fn keep_current<T>(session: Session, target: Loaded<T>, request: fn() -> Request)
where
    T: DeserializeOwned + Send + Sync + 'static,
{
    let load = move || {
        spawn_local(async move {
            let answer = session.call(request()).await;
            target.set(Some(answer));
        });
    };
    Effect::new(move |_| {
        session.token.track();
        load();
    });
    let timer = set_interval_with_handle(
        move || {
            if !session.token_wanted.get_untracked() {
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
}

/// A state in a word, coloured by its tone.
#[component]
fn Badge(#[prop(into)] text: String, tone: Tone) -> impl IntoView {
    view! { <span class=format!("badge {}", tone.class())>{text}</span> }
}

/// Why something could not be shown or done.
#[component]
fn FailureNote(failure: Failure) -> impl IntoView {
    view! { <p class="notice bad">{failure.message}</p> }
}

/// The loader's errors and warnings about a configuration. With `on_pick`, a diagnostic is a
/// button that hands its position over.
#[component]
fn Diagnostics(
    diagnostics: Vec<Diagnostic>,
    #[prop(optional)] on_pick: Option<Callback<(usize, usize)>>,
) -> impl IntoView {
    let rows = diagnostics
        .into_iter()
        .map(|diagnostic| {
            let tone = if diagnostic.is_error() {
                "bad"
            } else {
                "warning"
            };
            let position = match &diagnostic.file {
                Some(file) => format!("{file}:{}:{}", diagnostic.line, diagnostic.column),
                None => format!("{}:{}", diagnostic.line, diagnostic.column),
            };
            let (line, column) = (diagnostic.line, diagnostic.column);
            let place = match on_pick {
                Some(pick) => view! {
                    <button type="button" class="link" on:click=move |_| pick.run((line, column))>
                        {position}
                    </button>
                }
                .into_any(),
                None => view! { <span>{position}</span> }.into_any(),
            };
            view! {
                <li class=tone>
                    {place}
                    " "
                    <span class="severity">{diagnostic.severity}</span>
                    ": "
                    {diagnostic.message}
                </li>
            }
        })
        .collect_view();
    view! { <ul class="diagnostics">{rows}</ul> }
}
