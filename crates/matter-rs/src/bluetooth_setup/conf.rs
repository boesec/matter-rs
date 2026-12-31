//! The text of `main.conf`, the configuration file of `BlueZ`: what is set in it, and the two
//! settings of `matter-rs bluetooth setup` put in and taken out.
//!
//! Nothing here touches a file, and the module depends on nothing else of the binary, so that
//! a fuzz target can include it.
//!
//! - **`BlueZ` reads the file with `GLib`'s key file parser.** A line that is no section, no key
//!   and no comment makes it read nothing of the file; the last of several equal keys counts;
//!   two sections of the same name are one. This parser follows that.
//! - **What was there before is written into the file itself**, in a comment above each line
//!   that `setup` put in. So `undo` needs no other file, takes back only what is there, and
//!   finds nothing to take back in a file that somebody replaced.
//! - **Bytes, not text.** Everything that is not ours is kept as it is, line ends included.

use std::fmt;

/// The comment above a line that was added; the name of the key follows.
const ADDED: &str = "# Added by `matter-rs bluetooth setup`: ";
/// The comment above a line that was changed; the line as it was follows.
const CHANGED: &str = "# Changed by `matter-rs bluetooth setup`, before: ";
/// The comment above a section that was added.
const SECTION: &str = "# Section added by `matter-rs bluetooth setup`";
/// The comment at the top of a file that was made.
const MADE: &str = "# File made by `matter-rs bluetooth setup`";

/// A setting that `setup` makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Setting {
    /// `BlueZ` leaves the services of whoever connects alone: an iPhone or iPad stays connected.
    ReverseDiscovery,
    /// A connection the machine makes bears a gap of 4 s.
    SupervisionTimeout,
}

impl Setting {
    /// Both, in the order of the file.
    pub(crate) const ALL: [Self; 2] = [Self::ReverseDiscovery, Self::SupervisionTimeout];

    /// The section the key belongs to.
    pub(crate) const fn section(self) -> &'static str {
        match self {
            Self::ReverseDiscovery => "General",
            Self::SupervisionTimeout => "LE",
        }
    }

    /// The key.
    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::ReverseDiscovery => "ReverseServiceDiscovery",
            Self::SupervisionTimeout => "ConnectionSupervisionTimeout",
        }
    }

    /// The value `setup` writes. The timeout is in units of 10 ms.
    pub(crate) const fn value(self) -> &'static str {
        match self {
            Self::ReverseDiscovery => "false",
            Self::SupervisionTimeout => "400",
        }
    }

    /// Whether `value` says the same to `BlueZ` as the one `setup` writes.
    fn is_met_by(self, value: &[u8]) -> bool {
        match self {
            Self::ReverseDiscovery => matches!(value.trim_ascii_end(), b"false" | b"0"),
            // With a space behind it `BlueZ` takes it for no number.
            Self::SupervisionTimeout => integer(value) == Some(400),
        }
    }

    fn line(self) -> Vec<u8> {
        format!("{} = {}", self.key(), self.value()).into_bytes()
    }

    fn of_key(name: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|setting| setting.key().as_bytes() == name)
    }
}

/// Why the file is left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The file has a NUL byte: it is no text.
    NotText,
    /// This line (counted from 1) makes `BlueZ` read nothing of the file.
    Unreadable(usize),
    /// The connection interval and latency in the file do not go with a timeout of 4 s.
    Interval {
        /// The longest connection interval, in units of 1.25 ms.
        interval: u32,
        /// How many intervals a device may skip.
        latency: u32,
    },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotText => write!(f, "it is no text file"),
            Self::Unreadable(line) => write!(
                f,
                "line {line} is no section, no `key = value` and no comment, and BlueZ reads \
                 nothing of the whole file because of it; correct the line first"
            ),
            Self::Interval { interval, latency } => write!(
                f,
                "its section [LE] sets a longest connection interval of {interval} (units of \
                 1.25 ms) with a latency of {latency}, which does not go with a \
                 ConnectionSupervisionTimeout of 4 s: the timeout has to be longer than 2 x \
                 (1 + latency) x interval. Change MaxConnectionInterval or ConnectionLatency \
                 first"
            ),
        }
    }
}

/// What `undo` did with a setting that `setup` had made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TakenBack {
    /// The line that was added is gone.
    Removed(Setting),
    /// The line that was changed is as it was; its value.
    Restored(Setting, String),
    /// Somebody changed or removed the line since; it was left as it is.
    ChangedSince(Setting),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    None,
    Lf,
    CrLf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    text: Vec<u8>,
    end: End,
}

#[derive(Debug, PartialEq, Eq)]
enum Kind<'a> {
    /// Nothing, or a comment.
    Nothing,
    Section(&'a [u8]),
    Key(&'a [u8], &'a [u8]),
    Unreadable,
}

/// A comment of ours above a key.
#[derive(Debug, PartialEq, Eq)]
enum Mark {
    Added(Setting),
    Changed(Setting, Vec<u8>),
}

impl Mark {
    fn setting(&self) -> Setting {
        match self {
            Self::Added(setting) | Self::Changed(setting, _) => *setting,
        }
    }
}

/// The file, line by line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Conf {
    lines: Vec<Line>,
}

impl Conf {
    pub(crate) fn parse(bytes: &[u8]) -> Self {
        let lines = bytes
            .split_inclusive(|byte| *byte == b'\n')
            .map(|line| {
                let (text, end) = if let Some(text) = line.strip_suffix(b"\r\n") {
                    (text, End::CrLf)
                } else if let Some(text) = line.strip_suffix(b"\n") {
                    (text, End::Lf)
                } else {
                    (line, End::None)
                };
                Line {
                    text: text.to_vec(),
                    end,
                }
            })
            .collect();
        Self { lines }
    }

    /// What a file that does not exist yet begins with.
    pub(crate) fn made() -> Self {
        Self::parse(format!("{MADE}\n").as_bytes())
    }

    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for line in &self.lines {
            bytes.extend_from_slice(&line.text);
            bytes.extend_from_slice(match line.end {
                End::None => b"",
                End::Lf => b"\n",
                End::CrLf => b"\r\n",
            });
        }
        bytes
    }

    /// Whether `BlueZ` can read the file.
    pub(crate) fn check(&self) -> Result<(), Refusal> {
        if self.lines.iter().any(|line| line.text.contains(&0)) {
            return Err(Refusal::NotText);
        }
        let mut in_section = false;
        for (index, line) in self.lines.iter().enumerate() {
            match kind(&line.text) {
                Kind::Nothing => {}
                Kind::Section(_) => in_section = true,
                Kind::Key(..) if in_section => {}
                Kind::Key(..) | Kind::Unreadable => return Err(Refusal::Unreadable(index + 1)),
            }
        }
        Ok(())
    }

    /// The value `BlueZ` finds for the setting, if it is set.
    pub(crate) fn value(&self, setting: Setting) -> Option<String> {
        self.find(setting.section(), setting.key())
            .map(|(_, value)| String::from_utf8_lossy(value.trim_ascii_end()).into_owned())
    }

    /// Whether the setting is as `setup` makes it.
    pub(crate) fn is_met(&self, setting: Setting) -> bool {
        self.find(setting.section(), setting.key())
            .is_some_and(|(_, value)| setting.is_met_by(value))
    }

    /// Whether the line of the setting that counts is one `setup` wrote.
    pub(crate) fn is_ours(&self, setting: Setting) -> bool {
        let counts = self
            .find(setting.section(), setting.key())
            .map(|(line, _)| line);
        counts.is_some()
            && self
                .marks()
                .any(|(at, mark)| mark.setting() == setting && self.line_of(at, setting) == counts)
    }

    /// Whether anything in the file is from `setup`.
    pub(crate) fn has_marks(&self) -> bool {
        self.marks().next().is_some()
            || self
                .lines
                .iter()
                .any(|line| line.text == SECTION.as_bytes() || line.text == MADE.as_bytes())
    }

    /// The lines (counted from 1) that have one of the two keys in a section where `BlueZ`
    /// does not look for it, with the setting and the section.
    pub(crate) fn misplaced(&self) -> Vec<(usize, Setting, String)> {
        self.keys()
            .filter_map(|(line, section, name, _)| {
                let setting = Setting::of_key(name)?;
                (section != setting.section().as_bytes()).then(|| {
                    let section = String::from_utf8_lossy(section).into_owned();
                    (line + 1, setting, section)
                })
            })
            .collect()
    }

    /// Makes both settings, and says which were not made yet.
    ///
    /// # Errors
    ///
    /// A file `BlueZ` cannot read, or one the timeout does not go with; nothing is changed then.
    pub(crate) fn set_up(&mut self) -> Result<Vec<Setting>, Refusal> {
        self.check()?;
        let missing: Vec<Setting> = Setting::ALL
            .into_iter()
            .filter(|setting| !self.is_met(*setting))
            .collect();
        if missing.contains(&Setting::SupervisionTimeout) {
            self.check_interval()?;
        }
        for setting in &missing {
            self.set(*setting);
        }
        Ok(missing)
    }

    /// Takes back what `set_up` did and nothing else.
    pub(crate) fn undo(&mut self) -> Vec<TakenBack> {
        let mut done = Vec::new();
        loop {
            let Some((at, mark)) = self.marks().next() else {
                break;
            };
            let setting = mark.setting();
            done.push(match (self.line_of(at, setting), mark) {
                (Some(line), Mark::Added(_)) => {
                    self.remove(line);
                    TakenBack::Removed(setting)
                }
                (Some(line), Mark::Changed(_, before)) => {
                    let value = match kind(&before) {
                        Kind::Key(_, value) => {
                            String::from_utf8_lossy(value.trim_ascii_end()).into_owned()
                        }
                        _ => String::new(),
                    };
                    self.lines[line].text = before;
                    TakenBack::Restored(setting, value)
                }
                (None, _) => TakenBack::ChangedSince(setting),
            });
            self.remove(at);
        }
        // From the last to the first: the comment of a later section is no content of the
        // one before it.
        for at in (0..self.lines.len()).rev() {
            if self.lines[at].text != SECTION.as_bytes() {
                continue;
            }
            let is_header = self
                .lines
                .get(at + 1)
                .is_some_and(|line| matches!(kind(&line.text), Kind::Section(_)));
            let used = self
                .lines
                .iter()
                .skip(at + 2)
                .find(|line| !line.text.trim_ascii().is_empty())
                .is_some_and(|line| !matches!(kind(&line.text), Kind::Section(_)));
            if is_header && !used {
                self.remove(at + 1);
            }
            self.remove(at);
        }
        done
    }

    /// Whether the file was made by `setup` and, after `undo`, has nothing of anybody else in
    /// it: it is deleted then. Takes the comment that says so out.
    pub(crate) fn is_only_ours(&mut self) -> bool {
        let Some(at) = self
            .lines
            .iter()
            .position(|line| line.text == MADE.as_bytes())
        else {
            return false;
        };
        self.remove(at);
        self.lines
            .iter()
            .all(|line| line.text.trim_ascii().is_empty())
    }

    /// The Bluetooth specification wants a timeout longer than twice the time a device may
    /// stay silent; an adapter refuses a connection with other numbers.
    fn check_interval(&self) -> Result<(), Refusal> {
        // A number out of the range `BlueZ` accepts leaves the default of Linux.
        let number = |key, range: std::ops::RangeInclusive<u32>, default| {
            self.find("LE", key)
                .and_then(|(_, value)| integer(value))
                .filter(|number| range.contains(number))
                .unwrap_or(default)
        };
        let interval = number("MaxConnectionInterval", 0x0006..=0x0C80, 40);
        let latency = number("ConnectionLatency", 0..=0x01F3, 0);
        // 2 x (1 + latency) x interval x 1.25 ms < 4000 ms
        if (1 + latency) * interval < 1600 {
            Ok(())
        } else {
            Err(Refusal::Interval { interval, latency })
        }
    }

    fn set(&mut self, setting: Setting) {
        // A comment of ours whose line is gone or was changed says nothing any more.
        loop {
            let stale = self
                .marks()
                .filter(|(_, mark)| mark.setting() == setting)
                .map(|(at, _)| at)
                .find(|at| self.line_of(*at, setting).is_none());
            let Some(at) = stale else { break };
            self.remove(at);
        }
        if let Some(at) = self
            .find(setting.section(), setting.key())
            .map(|(line, _)| line)
        {
            let mut mark = CHANGED.as_bytes().to_vec();
            mark.extend_from_slice(&self.lines[at].text);
            self.lines[at].text = setting.line();
            self.insert(at, vec![mark]);
            return;
        }
        let mark = format!("{ADDED}{}", setting.key()).into_bytes();
        if let Some(at) = self.place(setting) {
            self.insert(at, vec![mark, setting.line()]);
        } else {
            let header = format!("[{}]", setting.section()).into_bytes();
            self.insert(
                self.lines.len(),
                vec![SECTION.as_bytes().to_vec(), header, mark, setting.line()],
            );
        }
    }

    /// Where a key that is not set goes: below the line that has it commented out, else below
    /// the header of its section.
    fn place(&self, setting: Setting) -> Option<usize> {
        let mut inside = false;
        let mut header = None;
        let mut template = None;
        for (index, line) in self.lines.iter().enumerate() {
            match kind(&line.text) {
                Kind::Section(name) => {
                    inside = name == setting.section().as_bytes();
                    if inside && header.is_none() {
                        header = Some(index);
                    }
                }
                Kind::Nothing if inside && is_template(&line.text, setting.key()) => {
                    template = Some(index);
                }
                _ => {}
            }
        }
        template.or(header).map(|index| index + 1)
    }

    /// Every key: its line, its section, its name and its value.
    fn keys(&self) -> impl Iterator<Item = (usize, &[u8], &[u8], &[u8])> {
        let mut section: Option<&[u8]> = None;
        self.lines
            .iter()
            .enumerate()
            .filter_map(move |(index, line)| match kind(&line.text) {
                Kind::Section(name) => {
                    section = Some(name);
                    None
                }
                Kind::Key(name, value) => section.map(|section| (index, section, name, value)),
                Kind::Nothing | Kind::Unreadable => None,
            })
    }

    /// The line of a key that counts, and its value: the last one.
    fn find(&self, section: &str, key: &str) -> Option<(usize, &[u8])> {
        self.keys()
            .filter(|(_, in_section, name, _)| {
                *in_section == section.as_bytes() && *name == key.as_bytes()
            })
            .last()
            .map(|(line, _, _, value)| (line, value))
    }

    /// Our comments above keys.
    fn marks(&self) -> impl Iterator<Item = (usize, Mark)> {
        self.lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| mark(&line.text).map(|mark| (index, mark)))
    }

    /// The line our comment at `at` stands for, as long as it is as we wrote it.
    fn line_of(&self, at: usize, setting: Setting) -> Option<usize> {
        for (index, line) in self.lines.iter().enumerate().skip(at + 1) {
            if mark(&line.text).is_some_and(|mark| mark.setting() == setting) {
                return None;
            }
            match kind(&line.text) {
                Kind::Section(_) => return None,
                Kind::Key(name, value) if name == setting.key().as_bytes() => {
                    return setting.is_met_by(value).then_some(index);
                }
                _ => {}
            }
        }
        None
    }

    /// Inserts lines before the line `at`. The end of the file stays as it is: with a line
    /// end or without.
    fn insert(&mut self, at: usize, texts: Vec<Vec<u8>>) {
        let end = self
            .lines
            .iter()
            .map(|line| line.end)
            .find(|end| *end != End::None)
            .unwrap_or(End::Lf);
        let mut new: Vec<Line> = texts.into_iter().map(|text| Line { text, end }).collect();
        if at == self.lines.len()
            && let Some(last) = self.lines.last_mut()
            && last.end == End::None
        {
            last.end = end;
            if let Some(last) = new.last_mut() {
                last.end = End::None;
            }
        }
        self.lines.splice(at..at, new);
    }

    /// Removes a line; the end of the file stays as it is, see [`Self::insert`].
    fn remove(&mut self, at: usize) {
        let removed = self.lines.remove(at);
        if at == self.lines.len()
            && removed.end == End::None
            && let Some(last) = self.lines.last_mut()
        {
            last.end = End::None;
        }
    }
}

fn mark(text: &[u8]) -> Option<Mark> {
    if let Some(key) = text.strip_prefix(ADDED.as_bytes()) {
        return Setting::of_key(key).map(Mark::Added);
    }
    let before = text.strip_prefix(CHANGED.as_bytes())?;
    match kind(before) {
        Kind::Key(name, _) => {
            Setting::of_key(name).map(|setting| Mark::Changed(setting, before.to_vec()))
        }
        _ => None,
    }
}

/// Reads a line as `GLib` does.
fn kind(text: &[u8]) -> Kind<'_> {
    let line = text.trim_ascii_start();
    if line.is_empty() || line[0] == b'#' {
        return Kind::Nothing;
    }
    if line[0] == b'['
        && let Some(close) = line.iter().position(|byte| *byte == b']')
        && line[close + 1..]
            .iter()
            .all(|byte| matches!(byte, b' ' | b'\t'))
    {
        let name = &line[1..close];
        let valid = !name.is_empty()
            && !name
                .iter()
                .any(|byte| *byte == b'[' || byte.is_ascii_control());
        return if valid {
            Kind::Section(name)
        } else {
            Kind::Unreadable
        };
    }
    let Some(equals) = line.iter().position(|byte| *byte == b'=') else {
        return Kind::Unreadable;
    };
    let name = line[..equals].trim_ascii_end();
    if is_key_name(name) {
        // A space at the end belongs to the value.
        Kind::Key(name, line[equals + 1..].trim_ascii_start())
    } else {
        Kind::Unreadable
    }
}

/// Whether a key may have this name: brackets only around a language at the end.
fn is_key_name(name: &[u8]) -> bool {
    let bracket = name
        .iter()
        .position(|byte| matches!(byte, b'[' | b']'))
        .unwrap_or(name.len());
    let (name, language) = name.split_at(bracket);
    if name.is_empty() || name.ends_with(b" ") {
        return false;
    }
    language.is_empty()
        || language
            .strip_prefix(b"[")
            .and_then(|rest| rest.strip_suffix(b"]"))
            .is_some_and(|language| {
                language.iter().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || !byte.is_ascii()
                        || matches!(byte, b'-' | b'_' | b'.' | b'@')
                })
            })
}

/// Whether a comment is the key commented out, as in the file `BlueZ` comes with.
fn is_template(text: &[u8], key: &str) -> bool {
    let Some(rest) = text.trim_ascii_start().strip_prefix(b"#") else {
        return false;
    };
    rest.trim_ascii_start()
        .strip_prefix(key.as_bytes())
        .is_some_and(|rest| rest.trim_ascii_start().starts_with(b"="))
}

/// A number as `BlueZ` reads it: decimal, or hexadecimal with `0x`, or octal with a leading
/// zero.
fn integer(value: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(value).ok()?;
    if !text.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else if text.len() > 1 && text.starts_with('0') {
        u32::from_str_radix(text, 8).ok()
    } else {
        text.parse().ok()
    }
}

/// What has to hold for every file; the fuzz target and the tests call it.
///
/// # Panics
///
/// When it does not hold.
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the entry of the fuzz target, which includes this file"
    )
)]
pub(crate) fn check_every_promise(bytes: &[u8]) {
    let conf = Conf::parse(bytes);
    assert_eq!(conf.to_bytes(), bytes, "reading keeps every byte");

    // Whatever is in it, taking back ends, and a second time has nothing to do.
    let mut undone = conf.clone();
    undone.undo();
    assert!(undone.marks().next().is_none());
    let once = undone.clone();
    assert!(undone.undo().is_empty());
    assert_eq!(undone, once);

    let mut done = conf.clone();
    let Ok(changed) = done.set_up() else {
        assert_eq!(done, conf, "a refusal changes nothing");
        return;
    };
    assert_eq!(done.check(), Ok(()), "BlueZ can read the result");
    for setting in Setting::ALL {
        assert!(done.is_met(setting));
        assert_eq!(done.is_ours(setting), {
            changed.contains(&setting) || conf.is_ours(setting)
        });
    }
    // Every other key counts as before.
    let others = |conf: &Conf| {
        conf.keys()
            .filter(|(_, section, name, _)| {
                Setting::of_key(name).is_none_or(|setting| setting.section().as_bytes() != *section)
            })
            .map(|(_, section, name, value)| (section.to_vec(), name.to_vec(), value.to_vec()))
            .collect::<Vec<_>>()
    };
    assert_eq!(others(&done), others(&conf));

    let mut again = done.clone();
    assert_eq!(again.set_up(), Ok(Vec::new()));
    assert_eq!(again, done, "a second time changes nothing");

    if !conf.has_marks() {
        let taken = done.undo();
        assert_eq!(taken.len(), changed.len());
        assert_eq!(done.to_bytes(), bytes, "undo gives the file back");
    }
}

#[cfg(test)]
mod tests;
