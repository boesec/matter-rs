//! The devices page: the bridged devices and whether they are reachable.

use leptos::prelude::*;
use matter_rs_ui_core::api::{Device, Devices, Request};
use matter_rs_ui_core::text::reachability;

use super::{Badge, FailureNote, Loaded, keep_current};
use crate::session::Session;

/// The devices page.
#[component]
pub(crate) fn DevicesPage() -> impl IntoView {
    let session = expect_context::<Session>();
    let devices: Loaded<Devices> = RwSignal::new(None);
    keep_current(session, devices, Request::devices);

    view! {
        <h2>"Devices"</h2>
        {move || match devices.get() {
            None => view! { <p class="muted">"Asking the service…"</p> }.into_any(),
            Some(Err(failure)) => view! { <FailureNote failure /> }.into_any(),
            Some(Ok(devices)) if devices.devices.is_empty() => {
                view! { <p class="muted">"The service bridges no device."</p> }.into_any()
            }
            Some(Ok(devices)) => {
                let rows = devices.devices.into_iter().map(device_row).collect_view();
                view! {
                    <table>
                        <thead>
                            <tr>
                                <th>"Device"</th>
                                <th>"Name"</th>
                                <th>"Kind"</th>
                                <th>"Adapter"</th>
                                <th>"Reachable"</th>
                            </tr>
                        </thead>
                        <tbody>{rows}</tbody>
                    </table>
                }
                    .into_any()
            }
        }}
    }
}

fn device_row(device: Device) -> impl IntoView {
    let kinds = device
        .parts
        .iter()
        .map(|part| match &part.label {
            Some(label) => format!("{} ({label})", part.kind),
            None => part.kind.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let (text, tone) = reachability(device.reachable);
    view! {
        <tr>
            <td>{device.key}</td>
            <td>{device.name}</td>
            <td>{kinds}</td>
            <td>{device.adapter}</td>
            <td><Badge text tone /></td>
        </tr>
    }
}
