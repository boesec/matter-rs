//! `matter-rs bluetooth setup|undo|show`: the two settings of `BlueZ` that matter-rs needs and
//! that only root can make (Cargo feature `ble`, Linux).
//!
//! `BlueZ` reads `/etc/bluetooth/main.conf` and no directory of additions, and offers a
//! program nothing for these settings. So the user runs this command once. It talks to
//! no service of ours, and neither the service nor the package ever runs it.
//!
//! - [`conf`] knows the text of the file: what is set, and what was there before.
//! - [`mod@file`] reads and replaces the file.
//! - This module has the commands: what they say, the question, the restart of `BlueZ`.

use std::io::{self, IsTerminal as _, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use crate::fail;

mod conf;
mod file;
#[cfg(test)]
mod tests;

use conf::{Conf, Setting, TakenBack};

/// The configuration file of `BlueZ`. Fixed: a file elsewhere is not the one `BlueZ` reads.
const MAIN_CONF: &str = "/etc/bluetooth/main.conf";
/// How the changed file is applied.
const RESTART: &str = "systemctl restart bluetooth";

/// What to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Make the settings.
    Setup(How),
    /// Take them back.
    Undo(How),
    /// Say what is set.
    Show,
}

/// How a change is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct How {
    /// Do not ask.
    pub(crate) yes: bool,
    /// Say what would change and change nothing.
    pub(crate) dry_run: bool,
}

/// What the commands need of the machine besides the file.
trait Machine {
    fn is_root(&self) -> bool;
    /// Whether systemd runs the services.
    fn has_systemd(&self) -> bool;
    /// Asks on the terminal; `None` without one.
    fn ask(&self, question: &str) -> Result<Option<String>, String>;
    /// Restarts `BlueZ`; the error is what systemd said.
    fn restart(&self) -> Result<(), String>;
}

struct ThisMachine;

impl Machine for ThisMachine {
    fn is_root(&self) -> bool {
        rustix::process::geteuid().is_root()
    }

    fn has_systemd(&self) -> bool {
        Path::new("/run/systemd/system").is_dir()
    }

    fn ask(&self, question: &str) -> Result<Option<String>, String> {
        if !io::stdin().is_terminal() {
            return Ok(None);
        }
        eprint!("{question}");
        let _ = io::stderr().flush();
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .map_err(|error| format!("cannot read the terminal: {error}"))?;
        Ok(Some(line))
    }

    fn restart(&self) -> Result<(), String> {
        let output = Command::new("systemctl")
            .args(["restart", "bluetooth"])
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("cannot run systemctl: {error}"))?;
        if output.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.trim().trim_end_matches('.');
        Err(if said.is_empty() {
            output.status.to_string()
        } else {
            said.to_owned()
        })
    }
}

/// Runs the command; the exit code is 0 when the settings are as asked for and 1 otherwise.
pub(crate) fn run(action: Action) -> ExitCode {
    match act(
        action,
        Path::new(MAIN_CONF),
        &ThisMachine,
        &mut io::stdout().lock(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => fail(&message),
    }
}

fn act(
    action: Action,
    path: &Path,
    machine: &dyn Machine,
    out: &mut dyn Write,
) -> Result<(), String> {
    let mut say = |text: &str| say(out, text);
    match action {
        Action::Setup(how) => setup(how, path, machine, &mut say),
        Action::Undo(how) => undo(how, path, machine, &mut say),
        Action::Show => show(path).map(|text| say(&text)),
    }
}

/// Prints at once: what is about to be done is read before the question about it. A reader
/// that went away changes nothing about the work.
fn say(out: &mut dyn Write, text: &str) {
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn setup(
    how: How,
    path: &Path,
    machine: &dyn Machine,
    say: &mut dyn FnMut(&str),
) -> Result<(), String> {
    check_root("setup", how, machine)?;
    let found = read(path)?;
    let before = found
        .as_ref()
        .map_or_else(Conf::made, |found| Conf::parse(&found.bytes));
    let mut after = before.clone();
    let missing = after
        .set_up()
        .map_err(|refusal| format!("{} was not changed: {refusal}", path.display()))?;
    if missing.is_empty() {
        say(&format!(
            "nothing to change: both settings are in {} already. BlueZ reads the file when it \
             starts; if it was not restarted since: `{RESTART}`\n",
            path.display()
        ));
        return Ok(());
    }
    let mut plan = if found.is_some() {
        format!("In {}:\n\n", path.display())
    } else {
        format!(
            "There is no {}, so BlueZ uses its defaults. A new file with:\n\n",
            path.display()
        )
    };
    for setting in &missing {
        plan += &format!(
            "  [{}] {}: {} -> {}\n      {}\n",
            setting.section(),
            setting.key(),
            shown(*setting, before.value(*setting)),
            shown(*setting, after.value(*setting)),
            purpose(*setting)
        );
    }
    plan += &misplaced(&before);
    say(&plan);
    if !confirm(how, machine, say, "setup", "Make the change?")? {
        return Ok(());
    }
    check_unchanged(path, found.as_ref())?;
    if let Some(found) = &found {
        // The file as it was before anything of ours was in it.
        if !before.has_marks() {
            let copy = found.keep_copy()?;
            say(&format!(
                "kept a copy of the file as it was: {}\n",
                copy.display()
            ));
        }
        found.replace(&after.to_bytes())?;
    } else {
        file::make(path, &after.to_bytes())?;
    }
    say(&format!("wrote {}\n", path.display()));
    apply(machine, path, say)?;
    say("`matter-rs bluetooth undo` takes the change back\n");
    Ok(())
}

fn undo(
    how: How,
    path: &Path,
    machine: &dyn Machine,
    say: &mut dyn FnMut(&str),
) -> Result<(), String> {
    check_root("undo", how, machine)?;
    let found = read(path)?;
    let before = Conf::parse(found.as_ref().map_or(&[], |found| &found.bytes));
    let Some(found) = found.filter(|_| before.has_marks()) else {
        say(&format!(
            "nothing to take back: {} has nothing from `matter-rs bluetooth setup`\n",
            path.display()
        ));
        return Ok(());
    };
    let mut after = before.clone();
    let taken = after.undo();
    let delete = after.is_only_ours();
    let mut plan = format!("In {}:\n\n", path.display());
    for one in &taken {
        let (setting, what) = match one {
            TakenBack::Removed(setting) => (*setting, String::from("taken out")),
            TakenBack::Restored(setting, value) => (
                *setting,
                format!("back to {}", shown(*setting, Some(value.clone()))),
            ),
            TakenBack::ChangedSince(setting) => (
                *setting,
                format!(
                    "changed since by somebody else, stays: {}",
                    shown(*setting, after.value(*setting))
                ),
            ),
        };
        plan += &format!("  [{}] {}: {what}\n", setting.section(), setting.key());
    }
    if delete {
        plan += "  Nothing else is in the file, which `setup` made: it is deleted\n";
    }
    // Comments of ours can be all that is left; BlueZ need not be restarted for those.
    let restart = Setting::ALL
        .into_iter()
        .any(|setting| before.value(setting) != after.value(setting));
    say(&plan);
    if restart {
        if !confirm(how, machine, say, "undo", "Take the change back?")? {
            return Ok(());
        }
    } else if how.dry_run {
        say("\nnothing was changed (--dry-run)\n");
        return Ok(());
    }
    check_unchanged(path, Some(&found))?;
    let bytes = after.to_bytes();
    if delete {
        found.delete()?;
        say(&format!("deleted {}\n", path.display()));
    } else {
        found.replace(&bytes)?;
        say(&format!("wrote {}\n", path.display()));
    }
    // The copy has done its duty when the file is again what it was. Otherwise it stays, for
    // whoever wants to look; it is never put back.
    let copy = found.copy_path();
    if let Ok(Some(kept)) = file::read(&copy) {
        if !delete && kept.bytes == bytes {
            kept.delete()?;
        } else {
            say(&format!(
                "the copy of the file from before the setup is still there: {}\n",
                copy.display()
            ));
        }
    }
    if restart {
        apply(machine, path, say)?;
    }
    let timeout = Setting::SupervisionTimeout;
    if before.is_met(timeout) && after.value(timeout).is_none() {
        say(
            "Linux keeps the 4 s for the Bluetooth adapters it knows until the machine is \
             restarted or the adapter is plugged in again: BlueZ sets only what is in the file\n",
        );
    }
    Ok(())
}

fn show(path: &Path) -> Result<String, String> {
    let mut text = String::new();
    let found = file::read(path)?;
    let conf = Conf::parse(found.as_ref().map_or(&[], |found| &found.bytes));
    if found.is_none() {
        text += &format!(
            "{} does not exist; BlueZ, where it is installed, uses its defaults\n",
            path.display()
        );
    } else {
        text += &format!("{}\n", path.display());
        if let Err(refusal) = conf.check() {
            text += &format!("  BlueZ does not read this file: {refusal}\n");
        }
    }
    for setting in Setting::ALL {
        let state = match (conf.is_met(setting), conf.is_ours(setting)) {
            (true, true) => "in place, set by `matter-rs bluetooth setup`",
            (true, false) => "in place, not set by `matter-rs bluetooth setup`",
            (false, _) => "not in place",
        };
        text += &format!(
            "  [{}] {}: {} ({state})\n      {}\n",
            setting.section(),
            setting.key(),
            shown(setting, conf.value(setting)),
            purpose(setting)
        );
    }
    text += &misplaced(&conf);
    if Setting::ALL
        .into_iter()
        .any(|setting| !conf.is_met(setting))
    {
        text += "`sudo matter-rs bluetooth setup` sets what is not in place\n";
    }
    Ok(text)
}

/// Reads the file for a change.
fn read(path: &Path) -> Result<Option<file::Found>, String> {
    let found = file::read(path)?;
    let directory = path.parent().unwrap_or(path);
    if found.is_none() && !directory.is_dir() {
        return Err(format!(
            "there is no {}: BlueZ, the Bluetooth service of Linux, is not installed (package \
             `bluez`)",
            directory.display()
        ));
    }
    Ok(found)
}

fn check_root(command: &str, how: How, machine: &dyn Machine) -> Result<(), String> {
    if how.dry_run || machine.is_root() {
        return Ok(());
    }
    Err(format!(
        "only root can change the settings of BlueZ: `sudo matter-rs bluetooth {command}`. \
         `--dry-run` shows the change without being root"
    ))
}

/// Says what the restart means and asks. `false` when nothing is to be done; a no is an
/// error, as in the other commands.
fn confirm(
    how: How,
    machine: &dyn Machine,
    say: &mut dyn FnMut(&str),
    command: &str,
    question: &str,
) -> Result<bool, String> {
    say(&if machine.has_systemd() {
        format!(
            "\nThen BlueZ is restarted (`{RESTART}`). Bluetooth devices that are connected to \
             this machine are disconnected by that, keyboards and headphones too.\n"
        )
    } else {
        String::from(
            "\nThis machine does not run systemd: BlueZ is not restarted by this command, and \
             you restart it afterwards.\n",
        )
    });
    if how.dry_run {
        say("nothing was changed (--dry-run)\n");
        return Ok(false);
    }
    if how.yes {
        return Ok(true);
    }
    match machine.ask(&format!("{question} [y/N] "))? {
        Some(answer) if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") => {
            Ok(true)
        }
        Some(_) => Err(String::from("nothing was changed")),
        None => Err(format!(
            "nothing was changed: there is no terminal to ask on; `matter-rs bluetooth \
             {command} --yes` does it without asking"
        )),
    }
}

/// The question can stand for a while; what was shown has to be what is changed.
fn check_unchanged(path: &Path, found: Option<&file::Found>) -> Result<(), String> {
    if file::read(path)?.as_ref() == found {
        Ok(())
    } else {
        Err(format!(
            "{} was changed by somebody else in the meantime; nothing was written, run the \
             command again",
            path.display()
        ))
    }
}

/// Has `BlueZ` read the changed file.
fn apply(machine: &dyn Machine, path: &Path, say: &mut dyn FnMut(&str)) -> Result<(), String> {
    if !machine.has_systemd() {
        say(
            "left to do: restart the Bluetooth service (bluetoothd) with the service manager \
             of this machine, or restart the machine; until then BlueZ goes on with the old \
             settings\n",
        );
        return Ok(());
    }
    machine.restart().map_err(|error| {
        format!(
            "{} is written, but BlueZ could not be restarted: {error}. Left to do: find the \
             reason (`systemctl status bluetooth`) and run `{RESTART}`, or restart the machine; \
             until then BlueZ goes on with the old settings",
            path.display()
        )
    })?;
    say("restarted BlueZ\n");
    Ok(())
}

/// A value with its unit.
fn shown(setting: Setting, value: Option<String>) -> String {
    match (setting, value) {
        (_, None) => String::from("not set"),
        (Setting::SupervisionTimeout, Some(value)) if value == setting.value() => {
            format!("{value} (4 s)")
        }
        (_, Some(value)) => value,
    }
}

/// What a setting is for and what it costs.
fn purpose(setting: Setting) -> &'static str {
    match setting {
        Setting::ReverseDiscovery => {
            "false: an iPhone or iPad can pair the bridge over Bluetooth. BlueZ then no longer \
             asks what a device offers that connects to this machine by itself"
        }
        Setting::SupervisionTimeout => {
            "400: a Bluetooth LE connection this machine makes, as the controller does, bears \
             gaps of 4 s on a weak signal (Linux: 420 ms)"
        }
    }
}

fn misplaced(conf: &Conf) -> String {
    conf.misplaced()
        .into_iter()
        .map(|(line, setting, section)| {
            format!(
                "  Line {line} has {} in [{section}], where BlueZ does not look for it; it stays \
                 as it is\n",
                setting.key()
            )
        })
        .collect()
}
