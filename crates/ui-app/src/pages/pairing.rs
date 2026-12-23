//! The pairing page: what identifies the node, and on request the pairing codes.

use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{Failure, Pairing, PairingCode, Request};
use matter_rs_ui_core::qr::Modules;
use matter_rs_ui_core::text::yes_no;

use super::{FailureNote, Loaded, keep_current};
use crate::session::Session;

/// The pairing page.
#[component]
pub(crate) fn PairingPage() -> impl IntoView {
    let session = expect_context::<Session>();
    let pairing: Loaded<Pairing> = RwSignal::new(None);
    keep_current(session, pairing, Request::pairing);

    // The codes are asked for when the user wants to see them and live in this page only:
    // leaving the page drops them.
    let code: Loaded<PairingCode> = RwSignal::new(None);
    let show = move |_| {
        spawn_local(async move {
            let answer = session.call(Request::pairing_code()).await;
            code.set(Some(answer));
        });
    };

    view! {
        <h2>"Pairing"</h2>
        {move || match pairing.get() {
            None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
            Some(Err(failure)) => view! { <FailureNote failure /> }.into_any(),
            Some(Ok(pairing)) => pairing_view(pairing).into_any(),
        }}
        <section>
            <h3>"Pairing code"</h3>
            <p>
                "The QR code and the manual code let anyone on the network commission the \
                 node. The service hands them out with the management token only and logs \
                 every time they are read."
            </p>
            {move || match code.get() {
                None => view! {
                    <button type="button" on:click=show>"Show the pairing code"</button>
                }
                .into_any(),
                Some(Err(failure)) => view! {
                    {code_failure(failure)}
                    <button type="button" on:click=show>"Try again"</button>
                }
                .into_any(),
                Some(Ok(shown)) => view! {
                    {code_view(&shown)}
                    <button type="button" on:click=move |_| code.set(None)>"Hide"</button>
                }
                .into_any(),
            }}
        </section>
    }
}

fn pairing_view(pairing: Pairing) -> impl IntoView {
    let window = match pairing.window_open {
        Some(true) => "open",
        Some(false) => "closed",
        None => "unknown",
    };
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
                <dd>{window}</dd>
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

fn code_view(code: &PairingCode) -> impl IntoView {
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
