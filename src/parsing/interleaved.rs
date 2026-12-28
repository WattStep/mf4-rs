//! Unsorted data groups: the records of several channel groups mixed in one
//! stream, each after its record id. A variable-length (VLSD) channel group
//! holds texts there, as `[id][u32 length][bytes]`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::MdfError;
use crate::parsing::record_decoder::{RecordDecoder, Sample};
use crate::parsing::record_stream::stream_entry;

/// Bytes between two marks. Finding a record reads at most this much too much.
const MARK_EVERY: u64 = 1 << 20;

/// Bytes of records passed on at once.
const RUN_BYTES: usize = 1 << 18;

/// Takes the sections of a stream, one after the other.
pub(crate) type Feed<'f> = &'f mut dyn FnMut(&[u8]) -> Result<(), MdfError>;

/// The records of one channel group in an unsorted data group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GroupRecords {
    /// The id in front of each record.
    pub(crate) id: u64,
    /// Bytes of a record after its id. Not used for texts.
    pub(crate) size: u64,
    /// A variable-length channel group.
    pub(crate) text: bool,
    /// Number of whole records.
    pub(crate) records: u64,
    /// Length of the group's stream without ids: whole records, or
    /// `[u32 length][bytes]` entries, to whose positions the records of
    /// another group refer.
    pub(crate) bytes: u64,
}

/// A record's place in the mixed stream, and what lies before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Mark {
    at: u64,
    /// Bytes of each group's stream before `at`.
    before: Vec<u64>,
}

/// Which record belongs to which group, found by one pass over the stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Interleaved {
    /// Bytes of the record ids.
    id_len: u8,
    /// The channel groups, in file order.
    groups: Vec<GroupRecords>,
    marks: Vec<Mark>,
    /// Where the last whole record ends.
    end: u64,
}

/// Tells the records of a mixed stream apart.
pub(crate) struct Framing {
    id_len: usize,
    /// By record id: position of the group, record bytes after the id, text.
    by_id: HashMap<u64, (usize, u64, bool)>,
    /// The same for ids below 256, which most files use.
    small: Vec<Option<(usize, u64, bool)>>,
}

/// The start of a record.
pub(crate) enum Next {
    Record {
        /// With its id.
        len: u64,
        group: usize,
        text: bool,
    },
    /// This many bytes are needed to tell.
    Needs(usize),
}

impl Framing {
    /// `groups`: record id, bytes after it, and whether they are texts.
    pub(crate) fn new(id_len: u8, groups: impl Iterator<Item = (u64, u64, bool)>) -> Result<Self, MdfError> {
        if !matches!(id_len, 1 | 2 | 4 | 8) {
            return Err(MdfError::InvalidFile(format!(
                "data group with several channel groups and record ids of {id_len} bytes"
            )));
        }
        let mut by_id = HashMap::new();
        let mut small = vec![None; 256];
        for (position, (id, size, text)) in groups.enumerate() {
            if by_id.insert(id, (position, size, text)).is_some() {
                return Err(MdfError::InvalidFile(format!(
                    "duplicate record id {id} in an unsorted data group"
                )));
            }
            if let Some(slot) = small.get_mut(id as usize).filter(|_| id < 256) {
                *slot = Some((position, size, text));
            }
        }
        Ok(Framing {
            id_len: id_len as usize,
            by_id,
            small,
        })
    }

    /// The record at the start of `bytes`.
    #[inline]
    pub(crate) fn next(&self, bytes: &[u8]) -> Result<Next, MdfError> {
        let Some(id) = bytes.get(..self.id_len) else {
            return Ok(Next::Needs(self.id_len));
        };
        let mut number = [0; 8];
        number[..self.id_len].copy_from_slice(id);
        let id = u64::from_le_bytes(number);
        let found = match id {
            0..=255 => self.small[id as usize],
            _ => self.by_id.get(&id).copied(),
        };
        let (group, size, text) =
            found.ok_or_else(|| MdfError::InvalidFile(format!("unknown record id {id} in unsorted data group")))?;
        let mut len = self.id_len as u64 + size;
        if text {
            let Some(length) = bytes.get(self.id_len..self.id_len + 4) else {
                return Ok(Next::Needs(self.id_len + 4));
            };
            len = self.id_len as u64 + 4 + u64::from(u32::from_le_bytes(length.try_into().unwrap()));
        }
        Ok(Next::Record { len, group, text })
    }
}

/// A record handed out by a [`Scan`].
pub(crate) struct Record<'a> {
    /// Its place in the stream.
    pub(crate) at: u64,
    pub(crate) group: usize,
    pub(crate) text: bool,
    /// With its id.
    pub(crate) bytes: &'a [u8],
}

/// A pass over the mixed stream, or over a part of it that starts at a record.
pub(crate) struct Scan<'f> {
    framing: &'f Framing,
    /// Where the next record starts: behind the last whole one, also after an
    /// error.
    pub(crate) at: u64,
    /// The length of the stream. A record that would go beyond it, and all
    /// after it, are left out: the recording was cut off.
    total: u64,
    /// No record starts from here on.
    written: u64,
    /// The start of a record that continues in the next section.
    carry: Vec<u8>,
    cut_off: bool,
}

impl<'f> Scan<'f> {
    pub(crate) fn new(framing: &'f Framing, at: u64, total: u64) -> Self {
        Scan {
            framing,
            at,
            total,
            written: total,
            carry: Vec::new(),
            cut_off: false,
        }
    }

    /// Pass on the records that end in `section`, the next one of the stream.
    pub(crate) fn feed(
        &mut self,
        mut section: &[u8],
        mut f: impl FnMut(Record<'_>) -> Result<(), MdfError>,
    ) -> Result<(), MdfError> {
        while !self.cut_off {
            let carried = !self.carry.is_empty();
            let bytes = if carried { &self.carry[..] } else { section };
            if bytes.is_empty() || self.at >= self.written {
                break;
            }
            let (needed, record) = match self.framing.next(bytes)? {
                Next::Needs(needed) => (needed as u64, None),
                Next::Record { len, group, text } => (len, Some((group, text))),
            };
            if needed > self.total.saturating_sub(self.at) {
                self.cut_off = true;
                break;
            }
            let needed = needed as usize;
            let Some((group, text)) = record.filter(|_| bytes.len() >= needed) else {
                if section.is_empty() {
                    break;
                }
                let missing = needed - self.carry.len();
                let (taken, rest) = section.split_at(missing.min(section.len()));
                self.carry.extend_from_slice(taken);
                section = rest;
                continue;
            };
            let bytes = &bytes[..needed];
            let at = self.at;
            f(Record { at, group, text, bytes })?;
            self.at += needed as u64;
            match carried {
                true => self.carry.clear(),
                false => section = &section[needed..],
            }
        }
        Ok(())
    }
}

impl Interleaved {
    /// Find the records of `groups` (id, bytes after it, whether they are
    /// texts) in a stream of `total` bytes, which `read` passes on. Records
    /// start only in the first `written` ones.
    pub(crate) fn locate(
        id_len: u8,
        groups: &[(u64, u64, bool)],
        (total, written): (u64, u64),
        read: impl FnOnce(u64, u64, Feed<'_>) -> Result<(), MdfError>,
    ) -> Result<Self, MdfError> {
        let framing = Framing::new(id_len, groups.iter().copied())?;
        // Marks take little memory next to the data, however many groups there are.
        let every = MARK_EVERY.max(groups.len() as u64 * 64);
        let mut records = vec![0u64; groups.len()];
        let mut bytes = vec![0u64; groups.len()];
        let mut marks: Vec<Mark> = Vec::new();
        let mut next_mark = 0;
        let mut scan = Scan::new(&framing, 0, total);
        scan.written = written;
        read(0, total, &mut |section| {
            scan.feed(section, |record| {
                if record.at >= next_mark {
                    marks.push(Mark {
                        at: record.at,
                        before: bytes.clone(),
                    });
                    next_mark = record.at + every;
                }
                records[record.group] += 1;
                bytes[record.group] += record.bytes.len() as u64 - u64::from(id_len);
                Ok(())
            })
        })?;
        let end = scan.at;
        Ok(Interleaved {
            id_len,
            groups: (groups.iter().zip(records).zip(bytes))
                .map(|((&(id, size, text), records), bytes)| GroupRecords {
                    id,
                    size,
                    text,
                    records,
                    bytes,
                })
                .collect(),
            marks,
            end,
        })
    }

    /// Check what an index says about a stream of `total` bytes.
    pub(crate) fn validate(&self, total: u64) -> Result<(), MdfError> {
        let sound = self.end <= total
            && (self.groups.iter()).all(|g| {
                let ids = g.records.checked_mul(u64::from(self.id_len));
                ids.and_then(|ids| ids.checked_add(g.bytes))
                    .is_some_and(|n| n <= self.end)
                    // The sum of two 32-bit sizes.
                    && g.size <= 2 * u64::from(u32::MAX)
                    && (g.text || g.records.checked_mul(g.size) == Some(g.bytes))
            })
            && (self.marks.iter()).all(|m| {
                m.before.len() == self.groups.len() && m.before.iter().zip(&self.groups).all(|(b, g)| *b <= g.bytes)
            })
            && (self.marks.first()).is_none_or(|m| m.at == 0 && m.before.iter().all(|&b| b == 0))
            && self.marks.last().is_none_or(|m| m.at <= self.end)
            && (self.marks.windows(2))
                .all(|w| w[0].at < w[1].at && w[0].before.iter().zip(&w[1].before).all(|(a, b)| a <= b));
        if !sound {
            return Err(broken());
        }
        Framing::new(self.id_len, self.framed()).map(drop)
    }

    pub(crate) fn framed(&self) -> impl Iterator<Item = (u64, u64, bool)> + '_ {
        self.groups.iter().map(|g| (g.id, g.size, g.text))
    }

    /// Bytes of the record ids.
    pub(crate) fn id_len(&self) -> u8 {
        self.id_len
    }

    pub(crate) fn group(&self, position: usize) -> Result<&GroupRecords, MdfError> {
        self.groups.get(position).ok_or_else(broken)
    }

    /// Where the last whole record ends.
    pub(crate) fn end(&self) -> u64 {
        self.end
    }

    /// Length of the records of group `position`, with their ids.
    pub(crate) fn record_length(&self, position: usize) -> Result<usize, MdfError> {
        Ok(self.id_len as usize + self.group(position)?.size as usize)
    }

    /// Leave out all but the first `records` records of group `position`, not
    /// one of texts. Returns how many bytes that are.
    pub(crate) fn keep(&mut self, position: usize, records: u64) -> u64 {
        let Some(group) = self.groups.get_mut(position).filter(|g| g.records > records) else {
            return 0;
        };
        let left_out = group.records - records;
        (group.records, group.bytes) = (records, records * group.size);
        for mark in &mut self.marks {
            mark.before[position] = mark.before[position].min(group.bytes);
        }
        left_out * (u64::from(self.id_len) + group.size)
    }

    /// Call `f` with the bytes `[from, to)` of the stream of group `position`,
    /// extended to whole records, one record at a time: its place in that
    /// stream and the record with its id.
    fn for_each(
        &self,
        position: usize,
        (from, to): (u64, u64),
        read: impl FnOnce(u64, u64, Feed<'_>) -> Result<(), MdfError>,
        mut f: impl FnMut(u64, &[u8]) -> Result<(), MdfError>,
    ) -> Result<(), MdfError> {
        let to = to.min(self.group(position)?.bytes);
        if from >= to {
            return Ok(());
        }
        let before = |mark: &Mark| mark.before.get(position).copied().unwrap_or(u64::MAX);
        let first = self.marks.partition_point(|m| before(m) <= from);
        let last = self.marks.partition_point(|m| before(m) < to);
        let mark = first
            .checked_sub(1)
            .and_then(|i| self.marks.get(i))
            .ok_or_else(broken)?;
        let end = self.marks.get(last).map_or(self.end, |m| m.at);
        let framing = Framing::new(self.id_len, self.framed())?;
        let mut at = before(mark);
        let mut scan = Scan::new(&framing, mark.at, end);
        read(mark.at, end, &mut |section| {
            scan.feed(section, |record| {
                if record.group != position {
                    return Ok(());
                }
                let start = at;
                at += record.bytes.len() as u64 - u64::from(self.id_len);
                if at > from && start < to {
                    f(start, record.bytes)?;
                }
                Ok(())
            })
        })?;
        if at < to {
            return Err(broken());
        }
        Ok(())
    }

    /// The records `[start, end)` of group `position`, in runs of whole
    /// records with their ids.
    pub(crate) fn for_each_run(
        &self,
        position: usize,
        (start, end): (u64, u64),
        read: impl FnOnce(u64, u64, Feed<'_>) -> Result<(), MdfError>,
        mut f: impl FnMut(&[u8]) -> Result<(), MdfError>,
    ) -> Result<(), MdfError> {
        let group = self.group(position)?;
        let end = end.min(group.records);
        if start >= end {
            return Ok(());
        }
        let size = group.size;
        if size == 0 {
            // Nothing but ids: they are all the same.
            let id = &group.id.to_le_bytes()[..self.id_len as usize];
            let at_once = (RUN_BYTES / id.len()) as u64;
            let run = id.repeat((end - start).min(at_once) as usize);
            let mut left = end - start;
            while left > 0 {
                let n = left.min(at_once);
                f(&run[..n as usize * id.len()])?;
                left -= n;
            }
            return Ok(());
        }
        let mut run = Vec::with_capacity(RUN_BYTES);
        let range = (start.saturating_mul(size), end.saturating_mul(size));
        self.for_each(position, range, read, |_, record| {
            if run.len() + record.len() > RUN_BYTES && !run.is_empty() {
                f(&run)?;
                run.clear();
            }
            run.extend_from_slice(record);
            Ok(())
        })?;
        match run.is_empty() {
            true => Ok(()),
            false => f(&run),
        }
    }

    /// The entries of the text group `position` that start in `[from, to]`,
    /// as `[u32 length][bytes]`, and where the first of them starts.
    pub(crate) fn entries(
        &self,
        position: usize,
        (from, to): (u64, u64),
        read: impl FnOnce(u64, u64, Feed<'_>) -> Result<(), MdfError>,
    ) -> Result<(u64, Vec<u8>), MdfError> {
        let mut entries = Vec::new();
        let mut first = None;
        self.for_each(position, (from, to.saturating_add(1)), read, |at, record| {
            first.get_or_insert(at);
            entries.extend_from_slice(&record[self.id_len as usize..]);
            Ok(())
        })?;
        Ok((first.unwrap_or(from), entries))
    }
}

/// An index holds unsorted data groups only if it is built from a file on
/// disk, and reads them only from one: that takes a pass over all data.
pub(crate) fn not_in_index() -> MdfError {
    MdfError::Unsupported(
        "unsorted data groups (records of several channel groups in the same data blocks) are supported by an \
         index only when it is built with `from_file` and reads from a local file; `repair_file` makes a sorted file, for which this \
         does not matter"
            .to_string(),
    )
}

fn broken() -> MdfError {
    MdfError::InvalidIndex("the places of the records of an unsorted data group do not fit the file".to_string())
}

/// The samples of a text channel whose entries start at `offsets` (`None`:
/// invalid). `entries` gives the part of the signal data that holds the
/// entries starting in a range, and where it starts.
pub(crate) fn texts<T: Sample>(
    decoder: &RecordDecoder<'_>,
    offsets: &[Option<u64>],
    entries: impl FnOnce((u64, u64)) -> Result<(u64, Vec<u8>), MdfError>,
) -> Result<Vec<T>, MdfError> {
    let present = || offsets.iter().flatten().copied();
    let (first, bytes) = match (present().min(), present().max()) {
        (Some(from), Some(to)) => entries((from, to))?,
        _ => (0, Vec::new()),
    };
    offsets
        .iter()
        .map(|offset| match offset {
            Some(offset) => decoder.decode_entry(stream_entry(&bytes, first, *offset)?),
            None => Ok(T::from_value(None)),
        })
        .collect()
}
