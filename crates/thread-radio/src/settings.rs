//! The radio as the configuration names it, and the arguments the agent is started with.
//!
//! The agent runs as root and the file these settings come from may be writable by the
//! service, which has no privilege. So every value is held to a narrow form before it becomes
//! an argument: the radio is a device node below `/dev`, never a program to start; names of
//! interfaces are names and nothing else. What is built here holds no secret: a Thread network
//! is given to the agent over D-Bus and never on its command line.

use std::fmt;

/// The agent as the package `matter-rs-otbr` installs it.
pub const AGENT_PATH: &str = "/usr/sbin/matter-rs-otbr-agent";

/// The systemd unit of the agent.
pub const AGENT_UNIT: &str = "matter-rs-otbr.service";

/// The Thread interface the agent creates when the configuration names none.
pub const DEFAULT_INTERFACE: &str = "wpan0";

/// The speed of the serial line when the configuration names none: what the firmware of most
/// radio sticks is built for.
pub const DEFAULT_BAUDRATE: u32 = 460_800;

/// The speeds the agent can set on a serial line.
pub const BAUDRATES: [u32; 17] = [
    9_600, 19_200, 38_400, 57_600, 115_200, 230_400, 460_800, 500_000, 576_000, 921_600, 1_000_000,
    1_152_000, 1_500_000, 2_000_000, 2_500_000, 3_000_000, 4_000_000,
];

/// The longest path of a radio.
const MAX_DEVICE_LEN: usize = 255;

/// The longest name of a network interface (Linux: 15 bytes).
const MAX_INTERFACE_LEN: usize = 15;

/// The Thread radio as the configuration names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioSettings {
    /// The serial device of the radio, such as `/dev/ttyACM0` or a name below
    /// `/dev/serial/by-id/`.
    pub device: String,
    /// The speed of the serial line.
    pub baudrate: u32,
    /// Whether the serial line uses hardware flow control.
    pub flow_control: bool,
    /// The name of the Thread interface the agent creates.
    pub interface: String,
    /// The interface of the local network the border router serves; `None` to take the one
    /// the default route of the machine leaves through when the agent starts.
    pub backbone: Option<String>,
    /// Whether the start of the agent lets the kernel forward IPv6 and keeps the local
    /// network's own router advertisements accepted on the backbone interface.
    pub forwarding: bool,
}

/// Why settings are no radio. Each names the key and the form it has to have.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SettingsError {
    /// The device is not a device node below `/dev`.
    #[error(
        "`device` must be the serial device of the radio: an absolute path below `/dev/` of \
         letters, digits and `. _ : + -`, such as `/dev/ttyACM0` or \
         `/dev/serial/by-id/usb-...`, at most 255 bytes"
    )]
    Device,
    /// The speed is none the agent can set.
    #[error(
        "`baudrate` must be a speed a serial line can have: 9600, 19200, 38400, 57600, \
         115200, 230400, 460800, 500000, 576000, 921600, 1000000, 1152000, 1500000, 2000000, \
         2500000, 3000000 or 4000000"
    )]
    Baudrate,
    /// The name of the Thread interface has not the form the agent and the bus need.
    #[error(
        "`interface` must be a name for the Thread interface: a lower-case letter, then \
         lower-case letters, digits and `_`, at most 15 bytes, such as `wpan0`"
    )]
    Interface,
    /// The name of the backbone interface is no name of a network interface.
    #[error(
        "`backbone` must be the name of a network interface: letters, digits and `. _ -`, \
         not beginning with `-`, at most 15 bytes, such as `eth0`"
    )]
    Backbone,
    /// The Thread interface and the backbone interface are the same.
    #[error("`interface` and `backbone` must be two interfaces")]
    SameInterface,
}

/// Whether `name` can be the name of a network interface of the local network.
#[must_use]
pub fn is_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_INTERFACE_LEN
        && !name.starts_with('-')
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

impl RadioSettings {
    /// Holds every value to its form.
    ///
    /// # Errors
    ///
    /// [`SettingsError`] for the first value that has not its form.
    pub fn validate(&self) -> Result<(), SettingsError> {
        let device = &self.device;
        let below_dev = device
            .strip_prefix("/dev/")
            .is_some_and(|rest| !rest.is_empty());
        if !below_dev
            || device.len() > MAX_DEVICE_LEN
            || !device.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | ':' | '+' | '-')
            })
            || device
                .split('/')
                .skip(1)
                .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err(SettingsError::Device);
        }
        if !BAUDRATES.contains(&self.baudrate) {
            return Err(SettingsError::Baudrate);
        }
        let interface = &self.interface;
        if interface.is_empty()
            || interface.len() > MAX_INTERFACE_LEN
            || !interface.starts_with(|c: char| c.is_ascii_lowercase())
            || !interface
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(SettingsError::Interface);
        }
        if let Some(backbone) = &self.backbone {
            if !is_interface_name(backbone) {
                return Err(SettingsError::Backbone);
            }
            if backbone == interface {
                return Err(SettingsError::SameInterface);
            }
        }
        Ok(())
    }

    /// The radio as the agent is told it: `OpenThread`'s URL of a radio co-processor on a
    /// serial line.
    #[must_use]
    pub fn radio_url(&self) -> String {
        let mut url = format!(
            "spinel+hdlc+uart://{}?uart-baudrate={}",
            self.device, self.baudrate
        );
        if self.flow_control {
            url.push_str("&uart-flow-control");
        }
        url
    }

    /// The arguments the agent is started with, for the backbone interface `backbone`.
    ///
    /// # Errors
    ///
    /// [`SettingsError`]: the settings or `backbone` have not their form. Nothing that has
    /// not is ever an argument.
    pub fn agent_arguments(&self, backbone: &str) -> Result<Vec<String>, SettingsError> {
        self.validate()?;
        if !is_interface_name(backbone) {
            return Err(SettingsError::Backbone);
        }
        if backbone == self.interface {
            return Err(SettingsError::SameInterface);
        }
        Ok(vec![
            String::from("-I"),
            self.interface.clone(),
            String::from("-B"),
            String::from(backbone),
            self.radio_url(),
        ])
    }

    /// The name the agent has on the system bus.
    #[must_use]
    pub fn bus_name(&self) -> String {
        format!("io.openthread.BorderRouter.{}", self.interface)
    }

    /// The object of the agent on the system bus.
    #[must_use]
    pub fn object_path(&self) -> String {
        format!("/io/openthread/BorderRouter/{}", self.interface)
    }
}

/// The settings as a line for people: the radio and its interfaces.
impl fmt::Display for RadioSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at {} baud, Thread interface {}",
            self.device, self.baudrate, self.interface
        )
    }
}

/// The interface the default route of this machine leaves through, read from the routes the
/// kernel prints: the IPv6 table (`/proc/net/ipv6_route`) first, then the IPv4 table
/// (`/proc/net/route`). `None` when neither names one; a name that is none is passed over.
#[must_use]
pub fn default_route_interface(ipv6_routes: &str, ipv4_routes: &str) -> Option<String> {
    // destination, its length, source, its length, next hop, metric, references, use,
    // flags, interface. The default route has a destination of length zero and a gateway.
    let ipv6 = ipv6_routes.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [_, length, _, _, next_hop, _, _, _, _, interface] = fields[..] else {
            return None;
        };
        (length == "00" && next_hop.chars().any(|c| c != '0') && is_interface_name(interface))
            .then(|| String::from(interface))
    });
    ipv6.or_else(|| {
        // Interface, destination, gateway, flags, ...; the first line names the columns.
        ipv4_routes.lines().skip(1).find_map(|line| {
            let mut fields = line.split_whitespace();
            let interface = fields.next()?;
            let destination = fields.next()?;
            (destination == "00000000" && is_interface_name(interface))
                .then(|| String::from(interface))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> RadioSettings {
        RadioSettings {
            device: String::from("/dev/ttyACM0"),
            baudrate: DEFAULT_BAUDRATE,
            flow_control: false,
            interface: String::from(DEFAULT_INTERFACE),
            backbone: None,
            forwarding: true,
        }
    }

    #[test]
    fn the_settings_become_the_arguments_of_the_agent() {
        assert_eq!(
            settings().agent_arguments("eth0"),
            Ok(vec![
                String::from("-I"),
                String::from("wpan0"),
                String::from("-B"),
                String::from("eth0"),
                String::from("spinel+hdlc+uart:///dev/ttyACM0?uart-baudrate=460800"),
            ])
        );
        let stick = RadioSettings {
            device: String::from(
                "/dev/serial/by-id/usb-Example_Stick_V1.0_0123456789abcdef-if00-port0",
            ),
            baudrate: 115_200,
            flow_control: true,
            interface: String::from("thread_1"),
            ..settings()
        };
        assert_eq!(
            stick.agent_arguments("enp3s0.20"),
            Ok(vec![
                String::from("-I"),
                String::from("thread_1"),
                String::from("-B"),
                String::from("enp3s0.20"),
                String::from(
                    "spinel+hdlc+uart:///dev/serial/by-id/usb-Example_Stick_V1.0_0123456789abcdef-if00-port0?uart-baudrate=115200&uart-flow-control"
                ),
            ])
        );
        assert_eq!(stick.bus_name(), "io.openthread.BorderRouter.thread_1");
        assert_eq!(stick.object_path(), "/io/openthread/BorderRouter/thread_1");
    }

    #[test]
    fn a_device_that_is_no_device_node_is_never_an_argument() {
        for device in [
            "",
            "/dev/",
            "ttyACM0",
            "dev/ttyACM0",
            "/etc/passwd",
            "/dev/../etc/passwd",
            "/dev/./ttyACM0",
            "/dev//ttyACM0",
            "/dev/ttyACM0/",
            "/dev/ttyACM0?forkpty-arg=1",
            "/dev/ttyACM0&uart-flow-control",
            "/dev/tty ACM0",
            "/dev/tty\nACM0",
            "/dev/tty#",
            "/dev/tty%2f",
            "/dev/ttyä",
            // Another kind of radio, which starts a program.
            "spinel+hdlc+forkpty:///bin/sh",
        ] {
            let settings = RadioSettings {
                device: String::from(device),
                ..settings()
            };
            assert_eq!(
                settings.validate(),
                Err(SettingsError::Device),
                "{device:?}"
            );
            assert_eq!(
                settings.agent_arguments("eth0"),
                Err(SettingsError::Device),
                "{device:?}"
            );
        }
        let long = RadioSettings {
            device: format!("/dev/{}", "a".repeat(MAX_DEVICE_LEN)),
            ..settings()
        };
        assert_eq!(long.validate(), Err(SettingsError::Device));
    }

    #[test]
    fn speeds_and_names_have_their_form() {
        for baudrate in [0, 1, 460_801, 12_345_678] {
            let settings = RadioSettings {
                baudrate,
                ..settings()
            };
            assert_eq!(
                settings.validate(),
                Err(SettingsError::Baudrate),
                "{baudrate}"
            );
        }
        for baudrate in BAUDRATES {
            let settings = RadioSettings {
                baudrate,
                ..settings()
            };
            assert_eq!(settings.validate(), Ok(()), "{baudrate}");
        }
        for interface in [
            "",
            "0wpan",
            "Wpan0",
            "wpan-0",
            "wpan.0",
            "wpan 0",
            "-I",
            "wpan0123456789ab",
            "wpan/0",
        ] {
            let settings = RadioSettings {
                interface: String::from(interface),
                ..settings()
            };
            assert_eq!(
                settings.validate(),
                Err(SettingsError::Interface),
                "{interface:?}"
            );
        }
        for backbone in [
            "",
            "-B",
            "eth 0",
            "eth0;reboot",
            "eth/0",
            "..",
            "abcdefghijklmnop",
        ] {
            let named = RadioSettings {
                backbone: Some(String::from(backbone)),
                ..settings()
            };
            assert_eq!(
                named.validate(),
                Err(SettingsError::Backbone),
                "{backbone:?}"
            );
            assert_eq!(
                settings().agent_arguments(backbone),
                Err(SettingsError::Backbone),
                "{backbone:?}"
            );
        }
        let same = RadioSettings {
            backbone: Some(String::from("wpan0")),
            ..settings()
        };
        assert_eq!(same.validate(), Err(SettingsError::SameInterface));
        assert_eq!(
            settings().agent_arguments("wpan0"),
            Err(SettingsError::SameInterface)
        );
    }

    #[test]
    fn the_interface_of_the_default_route_is_read() {
        let ipv6 = "\
fd000000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001     eth1
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000002 00000000 00450003     eth0
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo
";
        let ipv4 = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
wlan0\t0000A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
wlan0\t00000000\t0100A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
";
        assert_eq!(default_route_interface(ipv6, ipv4).as_deref(), Some("eth0"));
        // Without a default route for IPv6, the one for IPv4 says it.
        let no_default = ipv6.lines().next().expect("a line");
        assert_eq!(
            default_route_interface(no_default, ipv4).as_deref(),
            Some("wlan0")
        );
        assert_eq!(default_route_interface(no_default, ""), None);
        assert_eq!(default_route_interface("", ""), None);
        assert_eq!(default_route_interface("rubbish\n\0", "x\ny"), None);
        // A name that is none is not taken.
        let odd = "wl an0\t00000000\t0100A8C0\nwlan/0\t00000000\t1\n";
        assert_eq!(default_route_interface("", &format!("head\n{odd}")), None);
    }
}
