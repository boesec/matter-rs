//! The pairing page: what identifies the node, its commissioning window, and on request the
//! pairing codes.
//!
//! What is known about the window and in which words is decided in `matter-rs-ui-core`
//! ([`Board`]).

use std::time::Duration;

use leptos::ev;
use leptos::html::Select;
use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{Failure, Pairing, PairingCode, Request};
use matter_rs_ui_core::controller::words::time_left;
use matter_rs_ui_core::pairing::{Board, DEFAULT_WINDOW_MINUTES, WINDOW_MINUTES, open_request};
use matter_rs_ui_core::text::{Tone, yes_no};
use serde::de::IgnoredAny;

use super::controller::note;
use super::ecosystems::{EcosystemsView, SECTION};
use super::{FailureNote, Loaded, REFRESH, code_view, now};
use crate::session::Session;

/// How often the time left is counted.
const TICK: Duration = Duration::from_secs(1);

/// The pairing page.
#[component]
pub(crate) fn PairingPage() -> impl IntoView {
    let session = expect_context::<Session>();
    let board = RwSignal::new(Board::default());
    let load = move || {
        let mut number = 0;
        board.update_untracked(|board| number = board.ask());
        let sent = now();
        spawn_local(async move {
            let answer = session.call(Request::pairing()).await;
            board.update(|board| board.answered(number, sent, now(), answer));
        });
    };
    Effect::new(move |_| {
        session.token.track();
        load();
    });
    let waited = StoredValue::new(Duration::ZERO);
    let timer = set_interval_with_handle(
        move || {
            // The signal may be gone if the timer fires once more while the page is left.
            let Some(running) = board.try_with_untracked(|board| board.seconds_left().is_some())
            else {
                return;
            };
            if running {
                board.update(|board| board.tick(now()));
            }
            waited.update_value(|waited| *waited += TICK);
            if waited.get_value() >= REFRESH && !session.token_wanted.get_untracked() {
                waited.set_value(Duration::ZERO);
                load();
            }
        },
        TICK,
    );
    on_cleanup(move || {
        if let Ok(timer) = timer {
            timer.clear();
        }
    });

    // The codes are asked for when the user wants to see them and live in this page only:
    // leaving the page drops them.
    let code: Loaded<PairingCode> = RwSignal::new(None);
    let show = move |_| {
        spawn_local(async move {
            let answer = session.call(Request::pairing_code()).await;
            code.set(Some(answer));
        });
    };

    // Drawn again only when what is known of the node changes, not with every second.
    let answer = Memo::new(move |_| board.with(|board| board.answer().cloned()));
    let meaning = Memo::new(move |_| {
        board.with(|board| {
            board
                .meaning()
                .map(|(text, tone)| (String::from(text), tone))
        })
    });
    let no_code = Memo::new(move |_| board.with(Board::no_code));
    let ecosystems =
        Memo::new(move |_| answer.with(|answer| answer.as_ref()?.as_ref().ok()?.fabric_count));

    view! {
        <h2>"Pairing"</h2>
        {move || match answer.get() {
            None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
            Some(Err(failure)) => view! { <FailureNote failure /> }.into_any(),
            Some(Ok(pairing)) => pairing_view(&pairing, board).into_any(),
        }}
        <section>
            <h3>"Pairing code"</h3>
            <p>
                "The QR code and the manual code let anyone on the network commission the \
                 node while its commissioning window is open. The service hands them out with \
                 the management token only and logs every time they are read."
            </p>
            {move || no_code.get().map(|text| note((text.to_owned(), Tone::Neutral)))}
            {move || meaning.get().map(note)}
            <div class="actions">
                {move || match code.get() {
                    // There is nothing to ask for.
                    None if no_code.get().is_some() => ().into_any(),
                    None => view! {
                        <button type="button" on:click=show>"Show the pairing code"</button>
                    }
                    .into_any(),
                    Some(Err(_)) => view! {
                        <button type="button" on:click=show>"Try again"</button>
                    }
                    .into_any(),
                    Some(Ok(_)) => view! {
                        <button type="button" on:click=move |_| code.set(None)>"Hide"</button>
                    }
                    .into_any(),
                }}
                <WindowControls board on_change=Callback::new(move |()| load()) />
            </div>
            {move || {
                board
                    .with(|board| board.notice().map(str::to_owned))
                    .map(|text| note((text, Tone::Bad)))
            }}
            {move || match code.get() {
                None => ().into_any(),
                Some(Err(failure)) => code_failure(failure).into_any(),
                Some(Ok(shown)) => code_view(&shown).into_any(),
            }}
        </section>
        <EcosystemsView count=ecosystems on_change=Callback::new(move |()| load()) />
    }
}

/// Opening the commissioning window for a chosen time, or closing the one that is open.
#[component]
fn WindowControls(board: RwSignal<Board>, on_change: Callback<()>) -> impl IntoView {
    let session = expect_context::<Session>();
    let minutes = NodeRef::<Select>::new();
    let busy = RwSignal::new(false);
    let ask = move |request: Request| {
        busy.set(true);
        board.update(Board::asking);
        spawn_local(async move {
            let answer = session.call::<IgnoredAny>(request).await;
            // The page may have been left meanwhile.
            if board.try_update(|board| board.acted(answer)).is_some() {
                on_change.run(());
                busy.set(false);
            }
        });
    };
    let open = move |event: ev::SubmitEvent| {
        event.prevent_default();
        let request = minutes
            .get_untracked()
            .and_then(|minutes| open_request(&minutes.value()));
        if let Some(request) = request {
            ask(request);
        }
    };
    let offered = Memo::new(move |_| board.with(Board::offers_opening));
    let can_open = Memo::new(move |_| board.with(Board::can_open));
    let can_close = Memo::new(move |_| board.with(Board::can_close));
    let no_place = Memo::new(move |_| board.with(Board::no_place));
    let choices = WINDOW_MINUTES
        .map(|minutes| {
            view! {
                <option value=minutes.to_string() selected=minutes == DEFAULT_WINDOW_MINUTES>
                    {format!("{minutes} minutes")}
                </option>
            }
        })
        .collect_view();

    view! {
        <form class="actions" on:submit=open>
            // Kept while it is hidden, with what was chosen.
            <span class="actions" hidden=move || !offered.get()>
                <button
                    type="submit"
                    id="open-window"
                    disabled=move || busy.get() || !can_open.get()
                >
                    "Open commissioning window"
                </button>
                <label for="own-window-minutes">"for"</label>
                <select node_ref=minutes id="own-window-minutes">{choices}</select>
            </span>
            <Show when=move || can_close.get()>
                <button
                    type="button"
                    id="close-window"
                    disabled=move || busy.get()
                    on:click=move |_| ask(Request::close_own_window())
                >
                    "Close commissioning window"
                </button>
            </Show>
        </form>
        {move || no_place.get().map(|text| view! {
            <p class="hint">{text}</p>
            <div class="actions">
                <button type="button" on:click=move |_| show_ecosystems()>
                    "Show the ecosystems"
                </button>
            </div>
        })}
    }
}

/// Scrolls to the list of ecosystems. Not a link: what follows the `#` of the address is the
/// page that is shown.
fn show_ecosystems() {
    if let Some(section) = document().get_element_by_id(SECTION) {
        section.scroll_into_view();
    }
}

fn pairing_view(pairing: &Pairing, board: RwSignal<Board>) -> impl IntoView + use<> {
    let state = Memo::new(move |_| board.with(Board::state));
    let left = Memo::new(move |_| board.with(Board::seconds_left));
    let can_close = Memo::new(move |_| board.with(Board::can_close));
    view! {
        <section>
            <dl>
                <dt>"Discriminator"</dt>
                <dd>{pairing.discriminator}</dd>
                <dt>"Vendor id"</dt>
                <dd>{format!("0x{:04X}", pairing.vendor_id)}</dd>
                <dt>"Product id"</dt>
                <dd>{format!("0x{:04X}", pairing.product_id)}</dd>
                <dt>"Commissioned"</dt>
                <dd>{yes_no(pairing.commissioned)}</dd>
                <dt>"Commissioning window"</dt>
                <dd id="window-state">{move || state.get().word()}</dd>
                <Show when=move || can_close.get()>
                    <dt>"Time left"</dt>
                    <dd id="window-left" role="timer">
                        {move || {
                            left.get().map_or_else(|| String::from("unknown"), time_left)
                        }}
                    </dd>
                </Show>
            </dl>
        </section>
    }
}

fn code_failure(failure: Failure) -> impl IntoView {
    let hint = failure.is_token_not_configured().then(|| {
        view! {
            <p class="muted">
                "On the machine itself, `matter-rs pairing-info` prints the codes."
            </p>
        }
    });
    view! {
        <FailureNote failure />
        {hint}
    }
}
