//! The frame of the application: the navigation, the token and the page the address names.

use leptos::ev;
use leptos::prelude::*;
use matter_rs_ui_core::api::Token;
use matter_rs_ui_core::route::Page;

use matter_rs_ui_core::form::Section;

use crate::pages::{ConfigPage, DevicesPage, FormsPage, PairingPage, StatusPage};
use crate::session::Session;

/// The fragment of the page's address (`#/status`).
fn fragment() -> String {
    window().location().hash().unwrap_or_default()
}

/// The application.
#[component]
pub(crate) fn App() -> impl IntoView {
    let session = Session::restore();
    provide_context(session);

    let page = RwSignal::new(Page::from_fragment(&fragment()));
    // The listener lives as long as the document does.
    let _ = window_event_listener(ev::hashchange, move |_| {
        page.set(Page::from_fragment(&fragment()));
    });

    view! {
        <header>
            <h1>"matter-rs"</h1>
            <nav>
                {Page::ALL
                    .map(|target| {
                        view! {
                            <a href=target.fragment() class:current=move || page.get() == target>
                                {target.title()}
                            </a>
                        }
                    })
                    .collect_view()}
            </nav>
            <TokenBox />
        </header>
        <main>
            {move || match page.get() {
                Page::Status => view! { <StatusPage /> }.into_any(),
                Page::Devices => view! { <DevicesPage /> }.into_any(),
                Page::Pairing => view! { <PairingPage /> }.into_any(),
                Page::Adapters => view! { <FormsPage section=Section::Adapters /> }.into_any(),
                Page::DeviceSetup => view! { <FormsPage section=Section::Devices /> }.into_any(),
                Page::Config => view! { <ConfigPage /> }.into_any(),
            }}
        </main>
    }
}

/// Where the user enters the management token.
#[component]
fn TokenBox() -> impl IntoView {
    let session = expect_context::<Session>();
    let typed = RwSignal::new(String::new());
    let refused = RwSignal::new(false);
    let submit = move |event: ev::SubmitEvent| {
        event.prevent_default();
        match Token::new(&typed.get_untracked()) {
            Some(token) => {
                refused.set(false);
                session.set_token(Some(token));
                typed.set(String::new());
            }
            None => refused.set(true),
        }
    };

    view! {
        <form class="token" on:submit=submit>
            <label for="token">"Management token"</label>
            <input
                id="token"
                type="password"
                autocomplete="off"
                placeholder=move || {
                    if session.token.with(Option::is_some) { "set for this tab" } else { "none" }
                }
                prop:value=move || typed.get()
                on:input=move |event| typed.set(event_target_value(&event))
            />
            <button type="submit">"Use"</button>
            <Show when=move || session.token.with(Option::is_some)>
                <button type="button" on:click=move |_| session.set_token(None)>
                    "Forget"
                </button>
            </Show>
        </form>
        <Show when=move || refused.get()>
            <p class="notice bad">
                "That is not a token the service can have: a token is printable ASCII text."
            </p>
        </Show>
        <Show when=move || session.token_wanted.get()>
            <p class="notice bad">
                {move || {
                    if session.token.with(Option::is_some) {
                        "The service refused the token. Enter the management token of this \
                         service (`management.token` in its configuration)."
                    } else {
                        "This service answers with its management token only. Enter the token \
                         (`management.token` in its configuration); it is kept for this tab \
                         until it is closed."
                    }
                }}
            </p>
        </Show>
    }
}
