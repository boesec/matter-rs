//! The rules of the `[bluetooth]` section beyond its schema.

use toml::Spanned;
use toml::de::DeTable;

use super::{Build, bool_at, span_at, str_at, value_at};
use crate::diagnostic::Collector;
use crate::model::{ConfigFile, HostWifiBackend};

/// Bluetooth as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothConfig {
    /// Whether Bluetooth is used.
    pub enabled: bool,
    /// The adapter to use, by the name the system gives it; the first one the Bluetooth
    /// service has when none is named.
    pub adapter: Option<String>,
    /// Whether the node itself advertises over Bluetooth while its commissioning window is
    /// open. Never `true` while `enabled` is not.
    pub advertise: bool,
    /// What sets up the Wi-Fi of the machine for a node that is paired over Bluetooth.
    /// [`HostWifiBackend::Off`] while the node does not advertise: no commissioner would
    /// reach it to name a network.
    pub host_wifi: HostWifiBackend,
    /// Radios that other machines lend; `None` when none are accepted.
    pub proxy: Option<BluetoothProxyConfig>,
}

/// Radios lent by other machines, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothProxyConfig {
    /// The address a lending machine reaches the management API at, without a slash at its
    /// end; `None` when the file names none.
    pub url: Option<String>,
}

/// Whether `url` is an address a lending machine can be given: `ws://` or `wss://`, a host,
/// and nothing that is not part of an address or would take the place of the path the
/// service adds.
fn is_public_address(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("ws://")
        .or_else(|| url.strip_prefix("wss://"))
    else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    !host.is_empty()
        && !host.contains('@')
        && rest
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '?' | '#' | '"' | '\\' | '<' | '>'))
}

/// Checks the `[bluetooth]` section.
///
/// The outer `None` means the section is not usable (everything is reported); the inner `None`
/// that the file has no such section.
pub(super) fn resolve_bluetooth(
    file: Option<&ConfigFile>,
    document: &Spanned<DeTable<'_>>,
    build: &Build,
    out: &mut Collector<'_>,
) -> Option<Option<BluetoothConfig>> {
    if value_at(document, &["bluetooth"]).is_none() {
        return Some(None);
    }
    // Read from the document, so that the name is checked even when another part of the file
    // is not valid. A value of the wrong type is left to the structure check.
    let mut usable = true;
    if value_at(document, &["bluetooth", "adapter"]).is_some() && !build.ble {
        usable = false;
        out.error(
            &span_at(document, &["bluetooth", "adapter"]),
            "`bluetooth.adapter` names a radio of this machine, which needs the Cargo feature \
             `ble`, not compiled into this build",
        );
    } else if let Some(adapter) = str_at(document, &["bluetooth", "adapter"])
        && !adapter.is_empty()
        && !adapter
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        usable = false;
        out.error(
            &span_at(document, &["bluetooth", "adapter"]),
            "`bluetooth.adapter` must be the name of a Bluetooth adapter as the system gives \
             it, such as `\"hci0\"`: letters, digits, `_` and `-`",
        );
    }

    // Asked for, whether or not the section is switched on: a build that cannot do it says
    // so before somebody switches it on.
    let advertises = bool_at(document, &["bluetooth", "advertise"], false) == Some(true);
    if advertises && !build.ble {
        usable = false;
        out.error(
            &span_at(document, &["bluetooth", "advertise"]),
            "`bluetooth.advertise` advertises with a radio of this machine, which needs the \
             Cargo feature `ble`, not compiled into this build; a radio another machine lends \
             (`[bluetooth.proxy]`) does not advertise",
        );
    }

    // Asked for likewise. A value that is none of the backends is left to the structure
    // check.
    let sets_up_wifi =
        str_at(document, &["bluetooth", "host_wifi"]).is_some_and(|backend| backend != "off");
    if sets_up_wifi && !build.host_wifi {
        usable = false;
        out.error(
            &span_at(document, &["bluetooth", "host_wifi"]),
            "`bluetooth.host_wifi` sets up the Wi-Fi of this machine, which needs the Cargo \
             feature `host-wifi`, not compiled into this build",
        );
    }

    let lends = value_at(document, &["bluetooth", "proxy"]).is_some();
    let lending =
        lends && bool_at(document, &["bluetooth", "proxy", "enabled"], true) == Some(true);
    let enabled = bool_at(document, &["bluetooth", "enabled"], true) == Some(true);
    if lends && !build.ble_proxy {
        usable = false;
        out.error(
            &span_at(document, &["bluetooth", "proxy"]),
            "`[bluetooth.proxy]` needs the Cargo feature `ble-proxy`, which is not compiled \
             into this build",
        );
    } else if lends {
        if let Some(url) = str_at(document, &["bluetooth", "proxy", "url"])
            && !url.is_empty()
            && !is_public_address(url)
        {
            usable = false;
            out.error(
                &span_at(document, &["bluetooth", "proxy", "url"]),
                "`bluetooth.proxy.url` must be the address of the management API as the \
                 lending machine sees it: `ws://` or `wss://`, a host, and a port and a path \
                 prefix where needed, such as `\"wss://matter.example\"`",
            );
        }
        // The lent radio comes in over the management API: without it nobody can lend one.
        if lending && enabled && bool_at(document, &["management", "enabled"], false) != Some(true)
        {
            usable = false;
            out.error(
                &span_at(document, &["bluetooth", "proxy"]),
                "`[bluetooth.proxy]` is served by the management API, which is not switched \
                 on: add a `[management]` section with `enabled = true`",
            );
        }
    }

    let file = file?;
    let section = file.bluetooth.as_ref()?;
    if section.enabled && !section.advertise && str_at(document, &["mode"]) != Some("controller") {
        out.warning(
            &span_at(document, &["bluetooth"]),
            "the `[bluetooth]` section has no effect in bridge mode: Bluetooth is used by the \
             controller (`mode = \"controller\"`), and by the node itself only with \
             `advertise = true`",
        );
    } else if section.enabled
        && section.advertise
        && lending
        && str_at(document, &["mode"]) != Some("controller")
    {
        out.warning(
            &span_at(document, &["bluetooth", "proxy"]),
            "`[bluetooth.proxy]` has no effect in bridge mode: a lent radio is used by the \
             controller (`mode = \"controller\"`) and does not advertise",
        );
    } else if section.enabled && !build.ble && !lending {
        out.warning(
            &span_at(document, &["bluetooth"]),
            "the `[bluetooth]` section has no effect: this build has no radio of its own \
             (Cargo feature `ble`) and no `[bluetooth.proxy]` accepts one that is lent",
        );
    }
    let advertise = section.enabled && section.advertise;
    if section.enabled && !section.advertise && section.host_wifi != HostWifiBackend::Off {
        out.warning(
            &span_at(document, &["bluetooth", "host_wifi"]),
            "`bluetooth.host_wifi` has no effect without `advertise = true`: a commissioner \
             names the Wi-Fi network to a node it reached over Bluetooth",
        );
    }
    // A node that is found by radio and offers no network: allowed, and said, because the
    // commissioner gives up where the owner expects a pairing.
    if advertise && build.ble && section.host_wifi == HostWifiBackend::Off {
        out.warning(
            &span_at(document, &["bluetooth", "advertise"]),
            "`bluetooth.advertise` without `bluetooth.host_wifi`: the node advertises while \
             the machine has no network, and offers the commissioner that finds it no \
             network to set up. A commissioner of the Matter SDK's kind (chip-tool, the \
             apps of the ecosystems) then looks for the node on its own network and gives \
             up. Set `host_wifi`, so that the commissioner sets up the Wi-Fi of this \
             machine, or give the machine its network yourself before it is paired",
        );
    }
    if !usable {
        return None;
    }
    Some(Some(BluetoothConfig {
        enabled: section.enabled,
        adapter: section.adapter.clone(),
        advertise,
        host_wifi: if advertise {
            section.host_wifi
        } else {
            HostWifiBackend::Off
        },
        proxy: section
            .proxy
            .as_ref()
            .filter(|proxy| proxy.enabled)
            .map(|proxy| BluetoothProxyConfig {
                url: proxy
                    .url
                    .as_deref()
                    .map(|url| url.trim_end_matches('/').to_owned()),
            }),
    }))
}

#[cfg(test)]
mod tests {
    use super::is_public_address;

    #[test]
    fn a_public_address_is_a_websocket_address_without_a_query() {
        for good in [
            "ws://192.168.1.2:8080",
            "wss://matter.example",
            "wss://matter.example/",
            "wss://matter.example:8443/matter",
            "ws://[fd00::1]:8080",
        ] {
            assert!(is_public_address(good), "{good}");
        }
        for bad in [
            "",
            "matter.example",
            "https://matter.example",
            "wss://",
            "wss:///path",
            "wss://matter.example/?token=1",
            "wss://matter.example/#top",
            "wss://user:word@matter.example",
            "wss://matter.example/a b",
            "wss://matter.example/\u{e4}",
        ] {
            assert!(!is_public_address(bad), "{bad}");
        }
    }
}
