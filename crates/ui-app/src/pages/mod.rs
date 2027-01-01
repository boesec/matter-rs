//! The pages of the application and what they share.

mod config;
mod controller;
mod devices;
mod ecosystems;
mod exposure;
mod forms;
mod own_updates;
mod pairing;
mod radios;
mod sharing;
mod status;
mod updates;

use std::time::Duration;

use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{Diagnostic, Failure, PairingCode, Request};
use matter_rs_ui_core::editor::{Editor, Level};
use matter_rs_ui_core::qr::Modules;
use matter_rs_ui_core::text::Tone;
use serde::de::DeserializeOwned;
use web_sys::js_sys::Date;

pub(crate) use config::ConfigPage;
pub(crate) use controller::ControllerPage;
pub(crate) use devices::DevicesPage;
pub(crate) use forms::FormsPage;
pub(crate) use pairing::PairingPage;
pub(crate) use status::StatusPage;

use crate::session::Session;

/// How often a page that shows the state of the service asks for it again.
const REFRESH: Duration = Duration::from_secs(5);

/// The clock of the browser, since the Unix epoch. Not the time since the page was loaded: that
/// one may stand still while the machine sleeps.
fn now() -> Duration {
    Duration::try_from_secs_f64(Date::now() / 1000.0).unwrap_or_default()
}

/// What a page shows of something it asked the service for: nothing yet, the answer, or why
/// there is none.
type Loaded<T> = RwSignal<Option<Result<T, Failure>>>;

/// Keeps `target` current with the answer to `request`: asks once now, again whenever the
/// token or a signal that `request` reads changes, and every few seconds while the page is
/// shown. While the service waits for
/// the token nothing is asked, so that a page left open does not fill the service's log with
/// refusals.
fn keep_current<T>(
    session: Session,
    target: Loaded<T>,
    request: impl Fn() -> Request + Copy + 'static,
) where
    T: DeserializeOwned + Send + Sync + 'static,
{
    let load = move || {
        let request = request();
        spawn_local(async move {
            let answer = session.call(request).await;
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

/// The loader's errors and warnings about a file. `shown` is the path of the file the page
/// shows: a diagnostic about another file names it. With `on_pick`, a diagnostic about the
/// shown file is a button that hands its position over.
#[component]
fn Diagnostics(
    diagnostics: Vec<Diagnostic>,
    #[prop(into)] shown: String,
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
            let position = diagnostic.place(&shown);
            let (line, column) = (diagnostic.line, diagnostic.column);
            let place = match on_pick.filter(|_| diagnostic.is_in(&shown)) {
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

/// What a page that edits a file does with it: check, save, reload the service, load the
/// current version; and below the buttons what the service last said. The requests are the
/// editor's, and so is what it makes of the answers.
#[component]
fn EditorBar(
    editor: RwSignal<Option<Editor>>,
    busy: RwSignal<bool>,
    on_load: Callback<()>,
    #[prop(optional)] on_pick: Option<Callback<(usize, usize)>>,
) -> impl IntoView {
    let session = expect_context::<Session>();
    // One action at a time: the request the editor builds, and what it does with the answer.
    let validate = move |_| {
        let Some(request) = editor.with_untracked(|e| e.as_ref().map(Editor::validate_request))
        else {
            return;
        };
        busy.set(true);
        spawn_local(async move {
            let answer = session.call(request).await;
            editor.update(|editor| {
                if let Some(editor) = editor {
                    editor.validated(answer);
                }
            });
            busy.set(false);
        });
    };
    let save = move |_| {
        let Some(request) = editor.with_untracked(|e| e.as_ref().map(Editor::write_request)) else {
            return;
        };
        let sent = request.body.clone().unwrap_or_default();
        busy.set(true);
        spawn_local(async move {
            let answer = session.call(request).await;
            editor.update(|editor| {
                if let Some(editor) = editor {
                    editor.written(&sent, answer);
                }
            });
            busy.set(false);
        });
    };
    let reload = move |_| {
        busy.set(true);
        spawn_local(async move {
            let answer = session.call(Request::reload()).await;
            editor.update(|editor| {
                if let Some(editor) = editor {
                    editor.reloaded(answer);
                }
            });
            busy.set(false);
        });
    };

    // What the bar shows of the editor, each part redrawn only when it changes.
    let loaded = Memo::new(move |_| editor.with(Option::is_some));
    let dirty = Memo::new(move |_| editor.with(|e| e.as_ref().is_some_and(Editor::is_dirty)));
    let conflict =
        Memo::new(move |_| editor.with(|e| e.as_ref().is_some_and(Editor::has_conflict)));
    let notice = Memo::new(move |_| editor.with(|e| e.as_ref().and_then(|e| e.notice.clone())));
    let diagnostics = Memo::new(move |_| {
        editor.with(|editor| {
            editor
                .as_ref()
                .map(|editor| (editor.path().to_owned(), editor.diagnostics.clone()))
                .unwrap_or_default()
        })
    });
    let idle = move || !busy.get() && loaded.get();

    view! {
        <div class="actions">
            <button type="button" disabled=move || !idle() on:click=validate>"Validate"</button>
            <button type="button" disabled=move || !(idle() && dirty.get()) on:click=save>
                "Save"
            </button>
            <button type="button" disabled=move || !idle() on:click=reload>
                "Reload the service"
            </button>
            <button
                type="button"
                class:attention=move || conflict.get()
                disabled=move || busy.get()
                on:click=move |_| on_load.run(())
            >
                {move || {
                    if dirty.get() {
                        "Load the current version (discards the changes)"
                    } else {
                        "Load the current version"
                    }
                }}
            </button>
        </div>
        {move || {
            notice
                .get()
                .map(|notice| {
                    let class = match notice.level {
                        Level::Good => "notice good",
                        Level::Warning => "notice warning",
                        Level::Bad => "notice bad",
                    };
                    view! { <p class=class>{notice.text}</p> }
                })
        }}
        {move || {
            let (shown, diagnostics) = diagnostics.get();
            match on_pick {
                Some(on_pick) => view! { <Diagnostics diagnostics shown on_pick /> }.into_any(),
                None => view! { <Diagnostics diagnostics shown /> }.into_any(),
            }
        }}
    }
}

/// A pairing code: its QR code, drawn here from the payload, and its digits.
fn code_view(code: &PairingCode) -> impl IntoView + use<> {
    let picture = match Modules::encode(&code.qr_payload) {
        Some(modules) => {
            let side = modules.view_size();
            view! {
                <svg
                    class="qr"
                    role="img"
                    aria-label="Pairing QR code"
                    viewBox=format!("0 0 {side} {side}")
                >
                    <rect class="qr-light" width=side height=side />
                    <path class="qr-dark" d=modules.svg_path() />
                </svg>
            }
            .into_any()
        }
        None => view! {
            <p class="notice bad">"The QR payload does not fit a QR code."</p>
        }
        .into_any(),
    };
    view! {
        <div class="pairing-code">
            {picture}
            <dl>
                <dt>"Manual pairing code"</dt>
                <dd class="code">{code.manual_code.clone()}</dd>
                <dt>"QR payload"</dt>
                <dd class="code">{code.qr_payload.clone()}</dd>
            </dl>
        </div>
    }
}
