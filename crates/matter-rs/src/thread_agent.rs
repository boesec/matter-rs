//! `matter-rs thread agent`: starts the Thread border router agent with what `[thread.radio]`
//! says (Cargo feature `thread-radio`, Unix).
//!
//! The agent is a program of its own with a unit of its own; this command is what that unit
//! runs. It reads the `[thread.radio]` table of the configuration file, turns it into the
//! arguments of the agent and becomes the agent, so the radio is configured in one place
//! and the unit has no file of its own to edit. It is not the service: it runs as the unit
//! of the agent runs it, reads only the `[thread]` section, and ends when the agent is
//! started.
//!
//! - **No secret passes here.** The arguments name the serial device, its speed and two
//!   network interfaces. The agent takes a network over the system bus only and keeps it in
//!   its own state directory.
//! - **What is missing has an exit code of its own**, so the service can say why the agent
//!   does not run without reading its log: [`exit::RADIO_MISSING`] for a radio that is not
//!   plugged in, [`exit::AGENT_MISSING`] for an agent that is not installed,
//!   [`exit::NOT_CONFIGURED`] for a configuration that names no radio.
//! - **Forwarding.** A border router forwards between the Thread network and the local
//!   network, which the kernel does only when told. Unless `forwarding = false`, the command
//!   switches IPv6 forwarding on and lets the backbone interface keep accepting router
//!   advertisements, before it starts the agent.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use matter_rs_config::thread_radio_from_text;
use matter_rs_thread_radio::{default_route_interface, exit};

use crate::{EXIT_FAILURE, config_path};

/// What the machine is asked while the start is planned.
pub(crate) trait Machine {
    /// Whether something is at `path`.
    fn exists(&self, path: &Path) -> bool;
    /// The IPv6 and the IPv4 routes as the kernel prints them; empty where it prints none.
    fn routes(&self) -> (String, String);
}

/// This machine.
struct ThisMachine;

impl Machine for ThisMachine {
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn routes(&self) -> (String, String) {
        let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
        (read("/proc/net/ipv6_route"), read("/proc/net/route"))
    }
}

/// How the agent is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The agent.
    pub(crate) program: PathBuf,
    /// Its arguments.
    pub(crate) arguments: Vec<String>,
    /// The kernel settings to write before: the file and its value.
    pub(crate) settings: Vec<(PathBuf, &'static str)>,
}

/// Why the agent is not started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stop {
    /// The exit code.
    pub(crate) code: i32,
    /// A sentence for the log of the unit.
    pub(crate) message: String,
}

impl Stop {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Plans the start of `agent` from the text of a configuration file.
///
/// # Errors
///
/// [`exit::NOT_CONFIGURED`] for a file that names no radio or names one the agent cannot be
/// given, [`exit::RADIO_MISSING`] when the serial device is not there,
/// [`exit::AGENT_MISSING`] when the agent is not installed, and the general failure when the
/// machine has no default route yet to take the backbone interface from: that one passes.
pub(crate) fn plan(text: &str, agent: &Path, machine: &dyn Machine) -> Result<Plan, Stop> {
    let radio = match thread_radio_from_text(text) {
        Ok(Some(radio)) => radio,
        Ok(None) => {
            return Err(Stop::new(
                exit::NOT_CONFIGURED,
                "the configuration names no Thread radio (`[thread.radio]`), or switches it \
                 off: the border router agent is not started",
            ));
        }
        Err(message) => return Err(Stop::new(exit::NOT_CONFIGURED, message)),
    };
    if !machine.exists(agent) {
        return Err(Stop::new(
            exit::AGENT_MISSING,
            format!(
                "the border router agent {} is not installed (package `matter-rs-otbr`)",
                agent.display()
            ),
        ));
    }
    if !machine.exists(Path::new(&radio.device)) {
        return Err(Stop::new(
            exit::RADIO_MISSING,
            format!(
                "the radio {} is not there: is the stick plugged in?",
                radio.device
            ),
        ));
    }
    let backbone = match &radio.backbone {
        Some(backbone) => backbone.clone(),
        None => {
            let (ipv6, ipv4) = machine.routes();
            default_route_interface(&ipv6, &ipv4).ok_or_else(|| {
                Stop::new(
                    i32::from(EXIT_FAILURE),
                    "this machine has no default route to take the interface of the local \
                     network from; name it with `backbone` in `[thread.radio]`",
                )
            })?
        }
    };
    let arguments = radio
        .agent_arguments(&backbone)
        .map_err(|error| Stop::new(exit::NOT_CONFIGURED, format!("`[thread.radio]`: {error}")))?;
    let settings = if radio.forwarding {
        let of_backbone = PathBuf::from(format!("/proc/sys/net/ipv6/conf/{backbone}"));
        vec![
            // With forwarding on, the kernel takes router advertisements only where it is
            // told to: the local network must keep its addresses and its default route,
            // and learn the routes other border routers announce.
            (of_backbone.join("accept_ra"), "2"),
            (of_backbone.join("accept_ra_rt_info_max_plen"), "64"),
            (PathBuf::from("/proc/sys/net/ipv6/conf/all/forwarding"), "1"),
        ]
    } else {
        Vec::new()
    };
    Ok(Plan {
        program: agent.to_path_buf(),
        arguments,
        settings,
    })
}

/// Reads the configuration, and becomes the agent or says why not.
pub(crate) fn run(config: Option<PathBuf>, agent: Option<PathBuf>, print: bool) -> ExitCode {
    let stop = |stop: Stop| {
        eprintln!("error: {}", stop.message);
        ExitCode::from(u8::try_from(stop.code).unwrap_or(EXIT_FAILURE))
    };
    let path = match config_path(config) {
        Ok(path) => path,
        Err(message) => return stop(Stop::new(exit::NOT_CONFIGURED, message)),
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            return stop(Stop::new(
                exit::NOT_CONFIGURED,
                format!(
                    "cannot read the configuration file {}: {error}",
                    path.display()
                ),
            ));
        }
    };
    let agent = agent.unwrap_or_else(|| PathBuf::from(matter_rs_thread_radio::AGENT_PATH));
    let plan = match plan(&text, &agent, &ThisMachine) {
        Ok(plan) => plan,
        Err(reason) => return stop(reason),
    };
    if print {
        println!("{}", plan.program.display());
        for argument in &plan.arguments {
            println!("{argument}");
        }
        return ExitCode::SUCCESS;
    }
    for (file, value) in &plan.settings {
        // A machine that forwards already, or a container that may not be told: the agent
        // starts all the same, and the log of the unit says what was not set.
        if let Err(error) = std::fs::write(file, value) {
            eprintln!(
                "warning: cannot write {value} to {}: {error}. Devices on the Thread network \
                 are reached from the local network only when this machine forwards IPv6",
                file.display()
            );
        }
    }
    eprintln!(
        "starting the border router agent: {} {}",
        plan.program.display(),
        plan.arguments.join(" ")
    );
    let error = {
        use std::os::unix::process::CommandExt as _;
        std::process::Command::new(&plan.program)
            .args(&plan.arguments)
            .exec()
    };
    // Only reached when the agent could not be started.
    let code = if error.kind() == std::io::ErrorKind::NotFound {
        exit::AGENT_MISSING
    } else {
        i32::from(EXIT_FAILURE)
    };
    stop(Stop::new(
        code,
        format!(
            "cannot start the border router agent {}: {error}",
            plan.program.display()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine with these paths and this default route.
    struct Fake {
        present: Vec<&'static str>,
        default_route: Option<&'static str>,
    }

    impl Machine for Fake {
        fn exists(&self, path: &Path) -> bool {
            self.present
                .iter()
                .any(|present| Path::new(present) == path)
        }

        fn routes(&self) -> (String, String) {
            let ipv4 = self.default_route.map_or_else(String::new, |interface| {
                format!(
                    "Iface\tDestination\tGateway\tFlags\n{interface}\t00000000\t0101A8C0\t0003\n"
                )
            });
            (String::new(), ipv4)
        }
    }

    const AGENT: &str = "/usr/sbin/matter-rs-otbr-agent";

    fn machine() -> Fake {
        Fake {
            present: vec![AGENT, "/dev/ttyACM0"],
            default_route: Some("eth0"),
        }
    }

    fn planned(text: &str, machine: &Fake) -> Result<Plan, Stop> {
        plan(text, Path::new(AGENT), machine)
    }

    #[test]
    fn the_table_becomes_the_arguments_of_the_agent() {
        let plan = planned("[thread.radio]\ndevice = \"/dev/ttyACM0\"\n", &machine()).unwrap();
        assert_eq!(plan.program, Path::new(AGENT));
        assert_eq!(
            plan.arguments,
            [
                "-I",
                "wpan0",
                "-B",
                "eth0",
                "spinel+hdlc+uart:///dev/ttyACM0?uart-baudrate=460800"
            ]
        );
        // Forwarding is switched on, and the local network keeps its router advertisements.
        assert_eq!(
            plan.settings,
            [
                (PathBuf::from("/proc/sys/net/ipv6/conf/eth0/accept_ra"), "2"),
                (
                    PathBuf::from("/proc/sys/net/ipv6/conf/eth0/accept_ra_rt_info_max_plen"),
                    "64"
                ),
                (PathBuf::from("/proc/sys/net/ipv6/conf/all/forwarding"), "1"),
            ]
        );
    }

    #[test]
    fn every_key_of_the_table_is_used() {
        let plan = planned(
            "[thread.radio]\ndevice = \"/dev/ttyACM0\"\nbaudrate = 115200\nflow_control = true\n\
             interface = \"thread0\"\nbackbone = \"br-lan\"\nforwarding = false\n",
            &Fake {
                default_route: None,
                ..machine()
            },
        )
        .unwrap();
        assert_eq!(
            plan.arguments,
            [
                "-I",
                "thread0",
                "-B",
                "br-lan",
                "spinel+hdlc+uart:///dev/ttyACM0?uart-baudrate=115200&uart-flow-control"
            ]
        );
        assert_eq!(plan.settings, []);
    }

    #[test]
    fn a_file_without_a_radio_starts_nothing() {
        for text in [
            "",
            "mode = \"controller\"\n[thread]\n",
            "[thread.radio]\nenabled = false\ndevice = \"/dev/ttyACM0\"\n",
            "[thread]\nenabled = false\n[thread.radio]\ndevice = \"/dev/ttyACM0\"\n",
        ] {
            let stop = planned(text, &machine()).unwrap_err();
            assert_eq!(stop.code, exit::NOT_CONFIGURED, "{text}");
            assert!(stop.message.contains("names no Thread radio"), "{stop:?}");
        }
    }

    #[test]
    fn a_table_the_agent_cannot_be_given_starts_nothing_and_quotes_no_value() {
        for text in [
            "[thread.radio]\ndevice = \"/dev/ttyACM0?x --secret\"\n",
            "[thread.radio]\ndevice = \"/dev/ttyACM0\"\ninterface = \"-B\"\n",
            "[thread.radio]\ndevice = \"/dev/ttyACM0\"\nbaudrate = 1234\n",
            "[thread.radio]\ndevice = \"/dev/ttyACM0\"\nbackbone = \"eth0 --x\"\n",
            "[thread.radio\n",
            "[thread.radio]\n",
        ] {
            let stop = planned(text, &machine()).unwrap_err();
            assert_eq!(stop.code, exit::NOT_CONFIGURED, "{text}");
            assert!(!stop.message.contains("--"), "{stop:?}");
        }
    }

    #[test]
    fn what_is_missing_has_its_own_exit_code() {
        let text = "[thread.radio]\ndevice = \"/dev/ttyACM0\"\n";
        let no_agent = Fake {
            present: vec!["/dev/ttyACM0"],
            ..machine()
        };
        let stop = planned(text, &no_agent).unwrap_err();
        assert_eq!(stop.code, exit::AGENT_MISSING);
        assert!(stop.message.contains("not installed"), "{stop:?}");

        let no_radio = Fake {
            present: vec![AGENT],
            ..machine()
        };
        let stop = planned(text, &no_radio).unwrap_err();
        assert_eq!(stop.code, exit::RADIO_MISSING);
        assert!(stop.message.contains("plugged in"), "{stop:?}");

        // A machine that has no default route yet: that passes, so the unit tries again.
        let no_route = Fake {
            default_route: None,
            ..machine()
        };
        let stop = planned(text, &no_route).unwrap_err();
        assert_eq!(stop.code, i32::from(EXIT_FAILURE));
        assert!(stop.message.contains("`backbone`"), "{stop:?}");
    }
}
