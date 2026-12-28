//! The stored form of the groups: one record under [`KEY`].
//!
//! The record starts with a version byte. All integers are big-endian; a text is a `u32`
//! length and its UTF-8.
//!
//! | Part | Content |
//! |---|---|
//! | Groups | A count (`u32`), then per group: its id (`u16`), its name and its topic name (texts), a flag byte (bit 0: `set` allowed), its key (16 octets), the key revision (`u32`), a member count (`u32`) and per member the node (`u64`), the endpoint (`u16`), the key revision the device was given (`u32`, 0 for none), and a flag byte (bit 0: a refusal follows): the revision it was refused at (`u32`), the kind of the refusal (one byte) and what the device said (a text). |
//! | Clean-ups | A count (`u32`), then per clean-up: the node (`u64`), the group (`u16`), an endpoint count (`u32`) and the endpoints (`u16` each). |
//!
//! Groups and what their devices are still to drop change together, so they are one
//! record: the storage replaces a record as a whole, and a crash leaves the one before or
//! the one after. The record holds the keys of the groups; it lives in the state directory
//! with the fabric's own keys, which only the owner reads.
//!
//! Reading is strict and never panics: a record that is cut short, carries bytes after its
//! end, names a flag or a kind this version does not know, lists a group or a member twice
//! or holds a name no group can have is [`RecordError::Damaged`]; a record with a higher
//! version byte is [`RecordError::Newer`]. Neither is repaired or overwritten by the reader.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use matter_rs_engine::{EndpointId, GROUP_KEY_LEN, GroupId, NodeId, Secret};

use super::{Cleanup, Group, MAX_NAME_CHARS, Member, MemberRecord, Refusal, RefusalKind};
use crate::registry::RecordError;
use crate::registry::exposure::check_topic;

/// The storage key of the groups.
pub const KEY: &str = "controller/groups/state";

/// The version byte of the record this build writes.
pub const VERSION: u8 = 1;

/// The longest text a refusal keeps, in bytes: what a device answered, in words.
const MAX_DETAIL_BYTES: usize = 512;

struct Reader<'b> {
    rest: &'b [u8],
}

impl<'b> Reader<'b> {
    fn take(&mut self, length: usize) -> Result<&'b [u8], RecordError> {
        if self.rest.len() < length {
            return Err(RecordError::Damaged);
        }
        let (head, tail) = self.rest.split_at(length);
        self.rest = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], RecordError> {
        self.take(N)?.try_into().map_err(|_| RecordError::Damaged)
    }

    fn u8(&mut self) -> Result<u8, RecordError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, RecordError> {
        self.array().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> Result<u32, RecordError> {
        self.array().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Result<u64, RecordError> {
        self.array().map(u64::from_be_bytes)
    }

    /// A count of items that take at least `least` bytes each; a count the rest of the
    /// record cannot hold is refused before anything is allocated for it.
    fn count(&mut self, least: usize) -> Result<usize, RecordError> {
        let count = usize::try_from(self.u32()?).map_err(|_| RecordError::Damaged)?;
        if count > self.rest.len() / least.max(1) {
            return Err(RecordError::Damaged);
        }
        Ok(count)
    }

    fn flag(&mut self) -> Result<bool, RecordError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(RecordError::Damaged),
        }
    }

    fn text(&mut self) -> Result<String, RecordError> {
        let length = self.count(1)?;
        core::str::from_utf8(self.take(length)?)
            .map(String::from)
            .map_err(|_| RecordError::Damaged)
    }
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend(u32::try_from(text.len()).unwrap_or(u32::MAX).to_be_bytes());
    out.extend(text.as_bytes());
}

fn count(length: usize) -> [u8; 4] {
    u32::try_from(length).unwrap_or(u32::MAX).to_be_bytes()
}

/// `text` cut to at most `bytes` bytes at a character boundary.
fn cut(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The record of these groups and clean-ups.
pub(crate) fn write(groups: &BTreeMap<GroupId, Group>, cleanups: &[Cleanup]) -> Vec<u8> {
    let mut out = alloc::vec![VERSION];
    out.extend(count(groups.len()));
    for group in groups.values() {
        out.extend(group.id.raw().to_be_bytes());
        put_text(&mut out, &group.name);
        put_text(&mut out, &group.topic);
        out.push(u8::from(group.set_allowed));
        out.extend(group.key.expose());
        out.extend(group.revision.to_be_bytes());
        out.extend(count(group.members.len()));
        for (member, record) in &group.members {
            out.extend(member.node.raw().to_be_bytes());
            out.extend(member.endpoint.raw().to_be_bytes());
            out.extend(record.applied.to_be_bytes());
            match &record.refused {
                None => out.push(0),
                Some((revision, refusal)) => {
                    out.push(1);
                    out.extend(revision.to_be_bytes());
                    out.push(refusal.kind.code());
                    put_text(&mut out, cut(&refusal.detail, MAX_DETAIL_BYTES));
                }
            }
        }
    }
    out.extend(count(cleanups.len()));
    for cleanup in cleanups {
        out.extend(cleanup.node.raw().to_be_bytes());
        out.extend(cleanup.group.raw().to_be_bytes());
        out.extend(count(cleanup.endpoints.len()));
        for endpoint in &cleanup.endpoints {
            out.extend(endpoint.raw().to_be_bytes());
        }
    }
    out
}

/// Reads a record.
///
/// # Errors
///
/// See the module documentation.
pub(crate) fn read(bytes: &[u8]) -> Result<(BTreeMap<GroupId, Group>, Vec<Cleanup>), RecordError> {
    let (&version, rest) = bytes.split_first().ok_or(RecordError::Damaged)?;
    match version {
        VERSION => {}
        0 => return Err(RecordError::Damaged),
        newer => return Err(RecordError::Newer(newer)),
    }
    let mut reader = Reader { rest };
    let mut groups = BTreeMap::new();
    for _ in 0..reader.count(2 + 4 + 4 + 1 + GROUP_KEY_LEN + 4 + 4)? {
        let id = GroupId::new(reader.u16()?);
        let name = reader.text()?;
        let topic = reader.text()?;
        let characters = name.chars().count();
        if id.raw() == 0
            || characters == 0
            || characters > MAX_NAME_CHARS
            || name.chars().any(char::is_control)
            || check_topic(&topic).is_err()
        {
            return Err(RecordError::Damaged);
        }
        let set_allowed = reader.flag()?;
        let key = Secret::new(reader.array::<GROUP_KEY_LEN>()?);
        let revision = reader.u32()?;
        if revision == 0 {
            return Err(RecordError::Damaged);
        }
        let mut members = BTreeMap::new();
        for _ in 0..reader.count(8 + 2 + 4 + 1)? {
            let member = Member {
                node: NodeId::new(reader.u64()?),
                endpoint: EndpointId::new(reader.u16()?),
            };
            let applied = reader.u32()?;
            let refused = if reader.flag()? {
                let revision = reader.u32()?;
                let kind = RefusalKind::from_code(reader.u8()?).ok_or(RecordError::Damaged)?;
                let detail = reader.text()?;
                if detail.len() > MAX_DETAIL_BYTES {
                    return Err(RecordError::Damaged);
                }
                Some((revision, Refusal { kind, detail }))
            } else {
                None
            };
            let record = MemberRecord {
                applied,
                refused,
                failure: None,
            };
            if members.insert(member, record).is_some() {
                return Err(RecordError::Damaged);
            }
        }
        let group = Group {
            id,
            name,
            topic,
            set_allowed,
            key,
            revision,
            members,
        };
        if groups
            .values()
            .any(|other: &Group| other.topic == group.topic)
            || groups.insert(id, group).is_some()
        {
            return Err(RecordError::Damaged);
        }
    }
    let mut cleanups = Vec::new();
    for _ in 0..reader.count(8 + 2 + 4)? {
        let node = NodeId::new(reader.u64()?);
        let group = GroupId::new(reader.u16()?);
        let mut endpoints = Vec::new();
        for _ in 0..reader.count(2)? {
            endpoints.push(EndpointId::new(reader.u16()?));
        }
        cleanups.push(Cleanup {
            node,
            group,
            endpoints,
        });
    }
    if reader.rest.is_empty() {
        Ok((groups, cleanups))
    } else {
        Err(RecordError::Damaged)
    }
}

/// Feeds arbitrary bytes to the reader; for the fuzz target. What is read is written
/// again as the same record.
#[doc(hidden)]
pub fn fuzz(data: &[u8]) {
    if let Ok((groups, cleanups)) = read(data) {
        let written = write(&groups, &cleanups);
        let again = read(&written).expect("a record this build wrote is read");
        assert!(again.0 == groups && again.1 == cleanups);
    }
}
