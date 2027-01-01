//! The status page: the node, the adapters, the last reload and the updates of the service.

use leptos::prelude::*;
use matter_rs_ui_core::api::{ReloadReport, Request, Status};
use matter_rs_ui_core::text::{health, node_state, reload_summary, reload_tone, utc, yes_no};

use super::own_updates::OwnUpdatesView;
use super::{Badge, Diagnostics, FailureNote, Loaded, keep_current};
use crate::session::Session;

/// The status page.
#[component]
pub(crate) fn StatusPage() -> impl IntoView {
    let session = expect_context::<Session>();
    let status: Loaded<Status> = RwSignal::new(None);
    keep_current(session, status, Request::status);

    view! {
        <h2>"Status"</h2>
        {move || match status.get() {
            None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
            Some(Err(failure)) => view! { <FailureNote failure /> }.into_any(),
            Some(Ok(status)) => status_view(status).into_any(),
        }}
        // Beside the status and not within it: the card keeps what it knows while the service
        // restarts for an update and the status has no answer to show.
        <OwnUpdatesView />
    }
}

fn status_view(status: Status) -> impl IntoView {
    let (state, tone) = node_state(&status.node);
    let window = match status.node.window_open {
        Some(true) => "open",
        Some(false) => "closed",
        None => "unknown",
    };
    let fabrics = status
        .node
        .fabric_count
        .map_or_else(|| String::from("unknown"), |count| count.to_string());
    let adapters = if status.adapters.is_empty() {
        view! { <p class="muted">"The service runs no adapter."</p> }.into_any()
    } else {
        let rows = status
            .adapters
            .into_iter()
            .map(|adapter| {
                let (text, tone) = health(&adapter.health);
                view! {
                    <tr>
                        <td>{adapter.id}</td>
                        <td>{adapter.kind}</td>
                        <td><Badge text tone /></td>
                    </tr>
                }
            })
            .collect_view();
        view! {
            <div class="scroll">
                <table>
                    <thead>
                        <tr><th>"Adapter"</th><th>"Kind"</th><th>"Health"</th></tr>
                    </thead>
                    <tbody>{rows}</tbody>
                </table>
            </div>
        }
        .into_any()
    };
    let reload = match status.reload {
        None => view! {
            <p class="muted">"The configuration was not reloaded since the service started."</p>
        }
        .into_any(),
        Some(report) => reload_view(report).into_any(),
    };

    view! {
        <section>
            <h3>"Node"</h3>
            <dl>
                <dt>"State"</dt>
                <dd><Badge text=state tone /></dd>
                <dt>"Commissioned"</dt>
                <dd>{yes_no(status.node.commissioned)}</dd>
                <dt>"Commissioning window"</dt>
                <dd>{window}</dd>
                <dt>"Fabrics"</dt>
                <dd>{fabrics}</dd>
                <dt>"Service version"</dt>
                <dd>{status.version}</dd>
            </dl>
        </section>
        <section>
            <h3>"Adapters"</h3>
            {adapters}
        </section>
        <section>
            <h3>"Last reload"</h3>
            {reload}
        </section>
    }
}

fn reload_view(report: ReloadReport) -> impl IntoView {
    let tone = reload_tone(&report);
    let summary = reload_summary(&report);
    view! {
        <dl>
            <dt>"Result"</dt>
            <dd><Badge text=report.result.clone() tone /></dd>
            <dt>"When"</dt>
            <dd>{utc(report.time)}</dd>
            <dt>"Asked for by"</dt>
            <dd>{report.trigger.clone()}</dd>
        </dl>
        <p>{summary}</p>
        <Diagnostics diagnostics=report.diagnostics shown="" />
    }
}
