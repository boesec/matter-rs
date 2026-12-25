//! The devices page: the bridged devices and whether they are reachable.

use leptos::prelude::*;
use matter_rs_ui_core::api::{Device, Devices, Request};
use matter_rs_ui_core::text::{Tone, kinds, reachability, split_parts};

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
                    <div class="scroll">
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
                    </div>
                }
                    .into_any()
            }
        }}
    }
}

/// The rows of one configured device: the device itself, and below a split one the devices
/// its parts are shown as. Those share the device's adapter and reachability.
fn device_row(device: Device) -> impl IntoView {
    let parts = split_parts(&device);
    let (kind, split) = match &parts {
        Some(parts) => (format!("{} devices", parts.len()), true),
        None => (kinds(&device.parts), false),
    };
    let (text, tone) = reachability(device.reachable);
    let part_rows = parts
        .into_iter()
        .flatten()
        .map(|(name, kind)| {
            view! {
                <tr class="part">
                    <td></td>
                    <td>{name}</td>
                    <td>{kind}</td>
                    <td></td>
                    <td></td>
                </tr>
            }
        })
        .collect_view();
    view! {
        <tr>
            <td>{device.key}</td>
            <td>
                {device.name}
                {split.then(|| view! { " " <Badge text="split" tone=Tone::Neutral /> })}
            </td>
            <td>{kind}</td>
            <td>{device.adapter}</td>
            <td><Badge text tone /></td>
        </tr>
        {part_rows}
    }
}
