//! What is missing in the file of a recording that crashed or was never
//! finalized: which data blocks belong to which group or text channel
//! ([`Stream`]), how long each one really is, and which bytes of the file have
//! to change. [`repair_file`](crate::repair_file) writes a file with these
//! changes, `Mdf` makes them in memory: both must give the same data.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;

use crate::blocks::channel_block::{CN_DATA_LINK, ChannelBlock};
use crate::blocks::channel_group_block::{CG_FLAG_REMOTE_MASTER, CG_FLAG_VLSD, ChannelGroupBlock};
use crate::blocks::common::{BlockHeader, BlockParse, bytes_from, read_string_block, slice_at};
use crate::blocks::data_block::DataBlock;
use crate::blocks::data_group_block::DataGroupBlock;
use crate::blocks::data_list_block::DataListBlock;
use crate::blocks::dz_block::{self, DzBlock, DzInfo, HeaderListBlock, ZIP_TYPE_TRANSPOSE_DEFLATE};
use crate::blocks::header_block::HeaderBlock;
use crate::blocks::identification_block::IdentificationBlock;
use crate::blocks::limits::{ChannelLists, WalkLimits};
use crate::blocks::list_data_block::ListDataBlock;
use crate::error::MdfError;
use crate::parsing::decoder::{CN_FLAG_ALL_INVALID, check_value_validity, vlsd_offset};
use crate::parsing::interleaved::{Feed, Interleaved};
use crate::parsing::record_stream::{RecordSections, Section, VlsdStream};
use crate::types::RepairReport;

/// `id_unfin_flags` that are handled: the cycle counters (bit 0), the length
/// of the last `##DT` block (bit 2), the last `##DL` (bit 4) and the size of
/// variable-length channel groups (bit 5) are not up to date.
const CYCLE_COUNTERS: u16 = 1;
const LAST_DT_LENGTH: u16 = 1 << 2;
const LAST_DL: u16 = 1 << 4;
const TEXT_GROUP_SIZES: u16 = 1 << 5;

/// Offset of a `##DG` block's links to the next one and to its data.
const DG_NEXT_LINK: u64 = 24;
const DG_DATA_LINK: u64 = 40;

/// The blocks that can lie between or behind data blocks.
const BLOCK_IDS: [&[u8; 4]; 15] = [
    b"##DT", b"##DV", b"##SD", b"##DZ", b"##DL", b"##HL", b"##DG", b"##CG", b"##CN", b"##TX", b"##MD", b"##CC",
    b"##SI", b"##AT", b"##FH",
];

/// The writer splits the records of a group into blocks of this size, unless a
/// single one is longer.
const MAX_DT_LENGTH: u64 = 4 << 20;

/// Where the first block may be: behind the identification.
const FIRST_BLOCK: u64 = 64;

/// What to report, and what to change (`None`: nothing).
pub(crate) struct Outcome {
    pub(crate) report: RepairReport,
    pub(crate) changes: Option<Changes>,
    /// Whether a data group holds the records of several channel groups.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) unsorted: bool,
}

#[derive(Default)]
pub(crate) struct Changes {
    /// Bytes of the input that are kept.
    pub(crate) kept: u64,
    /// New blocks, written behind them, with their padding.
    pub(crate) appended: Vec<u8>,
    /// Bytes to overwrite, by position.
    pub(crate) patches: Vec<(u64, Vec<u8>)>,
    /// Data blocks whose length is among `patches`.
    pub(crate) resized: HashSet<u64>,
    /// Compressed blocks that `appended` has in a shorter form, by the address
    /// of the new one.
    pub(crate) shortened: HashMap<u64, u64>,
    /// Where the records of each unsorted data group are, by its address.
    pub(crate) places: HashMap<u64, Interleaved>,
}

impl Changes {
    /// Add `block` at the next multiple of 8 and return its address.
    pub(crate) fn append(&mut self, block: &[u8]) -> u64 {
        let end = self.kept + self.appended.len() as u64;
        let at = end.next_multiple_of(8);
        self.appended.resize((at - self.kept) as usize, 0);
        self.appended.extend_from_slice(block);
        at
    }

    pub(crate) fn patch(&mut self, position: u64, value: u64) {
        self.patches.push((position, value.to_le_bytes().to_vec()));
    }
}

/// One data block of a [`Stream`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Block {
    pub(crate) addr: u64,
    /// Bytes of its (uncompressed) data section that are used.
    pub(crate) len: u64,
    /// `dz_zip_type` of a `##DZ` block.
    zip: Option<u8>,
    /// The file ends before the block does.
    cut: bool,
}

impl Block {
    /// A whole, uncompressed block.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn new(addr: u64, len: u64) -> Self {
        Block {
            addr,
            len,
            zip: None,
            cut: false,
        }
    }
}

/// The data blocks of a channel group or a text channel, in order.
struct Stream {
    /// Position of the link to them.
    link: u64,
    target: u64,
    /// Whether it is signal data (`##SD`).
    signal: bool,
    /// Bytes per record; 0 for signal data, 1 for the mixed records of an
    /// unsorted data group.
    record_size: u64,
    /// The records of several groups are mixed.
    mixed: bool,
    blocks: Vec<Block>,
    /// Bytes in `blocks`, kept up to date while blocks are assigned.
    len: u64,
    /// `blocks` as the input lists them.
    listed: Vec<Block>,
    /// Addresses of the `##DL` and `##HL` blocks.
    lists: Vec<u64>,
    /// Block links that are NIL.
    nil: bool,
    /// A block or list is not, or not completely, in the file.
    cut: bool,
    /// Blocks listed after the place where the list breaks off.
    refused: Vec<u64>,
    /// Blocks that no list names may belong here.
    takes: bool,
    /// Nothing can be added: a block that may belong here could not be
    /// assigned, so a later one would leave a hole, or the last block is still
    /// open. The stream still counts as a possible owner.
    blocked: bool,
}

/// Bytes in the data sections of `blocks`.
fn total_len(blocks: &[Block]) -> u64 {
    blocks.iter().fold(0, |n, b| n.saturating_add(b.len))
}

impl Stream {
    /// Position of the last block, or of the link to the first one.
    fn last(&self) -> u64 {
        self.blocks.last().map_or(self.link, |b| b.addr)
    }
}

/// A text or byte channel of variable length.
struct TextChannel {
    addr: u64,
    block: ChannelBlock,
    values: Values,
    /// Its values were never written.
    lost: bool,
}

/// Where the values of a text channel are.
#[derive(Clone, Copy)]
enum Values {
    Stream(usize),
    /// In the group at this position of the same unsorted data group.
    Group(usize),
}

impl Values {
    fn stream(self) -> Option<usize> {
        match self {
            Values::Stream(stream) => Some(stream),
            Values::Group(_) => None,
        }
    }
}

/// An unsorted data group.
struct Mixed {
    addr: u64,
    id_len: u8,
    stream: usize,
    /// Record id, bytes after it, and whether they are texts.
    framed: Vec<(u64, u64, bool)>,
    /// Whether its records are to be found.
    open: bool,
    places: Option<Interleaved>,
}

struct Group {
    cg_addr: u64,
    block: ChannelGroupBlock,
    id_len: u8,
    stream: usize,
    /// In an unsorted data group: its number and the position in it.
    mixed: Option<(usize, usize)>,
    texts: Vec<TextChannel>,
    /// Whether the group is to be repaired.
    open: bool,
}

/// How the file is to be treated.
#[derive(Clone, Copy)]
struct Policy {
    /// It carries the `MDF     ` mark.
    finished: bool,
    /// It was written by this crate.
    own: bool,
    flags: u16,
}

/// A block that no stream has yet.
struct Candidate {
    block: Block,
    /// Whether it holds signal data.
    signal: bool,
    /// The record size that a transposed `##DZ` block names.
    columns: Option<u64>,
    shape: Shape,
}

/// What decides how many bytes of a block are records of a given size.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Shape {
    /// Bytes of data that are in the file.
    len: u64,
    /// Bytes of data that the header states.
    declared: u64,
    open: Option<OpenEnd>,
}

/// The data of a block whose header does not tell its length.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct OpenEnd {
    /// Bytes up to the next block, or up to the end of the file (`at_end`).
    room: u64,
    /// The same without zeros at the end.
    written: u64,
    at_end: bool,
}

impl Shape {
    /// How many bytes of the block are records of `size` bytes, or `None` if it
    /// cannot hold such records.
    fn records_len(&self, size: u64) -> Option<u64> {
        if size == 0 {
            return None;
        }
        let Some(OpenEnd { room, written, at_end }) = self.open else {
            return self.declared.is_multiple_of(size).then_some(self.len);
        };
        let whole = room - room % size;
        if at_end {
            return Some(written.div_ceil(size).saturating_mul(size).min(whole).max(self.len));
        }
        if room - whole >= 8 || written > whole {
            return None;
        }
        // Small records of zeros cannot be told from the padding.
        let mut len = whole;
        while len > 0 && room - (len - size) < 8 && written <= len - size {
            len -= size;
        }
        Some(len)
    }
}

/// The blocks that [`Repair::find_blocks`] comes across.
#[derive(Default)]
struct Found {
    /// Where a block starts, also those reached through links.
    starts: BTreeSet<u64>,
    /// Blocks of records and signal data.
    data: Vec<u64>,
    lists: Vec<u64>,
    /// All others that are complete, with their ends.
    other: Vec<(u64, u64)>,
    /// Blocks that are longer than their headers say.
    open: HashMap<u64, OpenEnd>,
    /// Bytes of the file without zeros at its end.
    written: u64,
}

impl Found {
    /// The first block behind `position`.
    fn next(&self, position: u64) -> Option<u64> {
        let behind = (Bound::Excluded(position), Bound::Unbounded);
        self.starts.range(behind).next().copied()
    }

    /// Forget what was found behind `position`: it may be records that look
    /// like blocks.
    fn forget_behind(&mut self, position: u64) {
        self.data.retain(|&addr| addr <= position);
        self.lists.retain(|&addr| addr <= position);
        self.other.retain(|&(addr, _)| addr <= position);
        self.open.retain(|&addr, _| addr <= position);
    }
}

/// Which streams can own a block, without looking at each one for each block.
#[derive(Default)]
struct Owners {
    /// The stream of each block that has one.
    of: HashMap<u64, usize>,
    /// Streams of records (`false`) or signal data by their length.
    by_len: HashMap<(bool, u64), SameLen>,
}

#[derive(Default)]
struct SameLen {
    streams: Vec<usize>,
    /// Blocks that none of `streams` can get.
    hopeless: HashSet<(Shape, Option<u64>)>,
}

/// The streams with records of one size, or those of signal data.
struct SizeClass {
    size: u64,
    /// In the order of their last blocks.
    streams: Vec<usize>,
    /// How many of `streams` end before the block in question.
    before: usize,
    blocked: bool,
}

struct Repair<'a> {
    data: &'a [u8],
    policy: Policy,
    streams: Vec<Stream>,
    groups: Vec<Group>,
    mixed: Vec<Mixed>,
    /// Address of each data group, and the number of groups and streams in
    /// front of it.
    data_groups: Vec<(u64, usize, usize)>,
    /// Record count of groups that are left alone.
    other_records: u64,
    /// The metadata of the last groups is not completely in the file.
    left_out: bool,
    unsupported: Option<&'static str>,
    /// Length of the longest `##DT` block the writer can have made.
    longest: u64,
    /// For the record sizes of streams that are `blocked`, and for signal data
    /// (`true`), the length of the shortest such stream.
    blocked: BTreeMap<(bool, u64), u64>,
    /// Links still allowed: all links together cannot be longer than the file.
    links: u64,
    /// Metadata blocks reached through links, with their ends.
    metadata: HashMap<u64, u64>,
    /// Blocks that a list names, wherever it belongs.
    named: HashSet<u64>,
    /// `##DZ` blocks to be written anew, by the address of the old one.
    rewritten: HashMap<u64, Vec<u8>>,
    /// Bytes of records whose text is not in the file.
    without_text: u64,
    /// Links to change.
    patches: Vec<(u64, u64)>,
    /// Streams of records whose changes are written.
    written: HashSet<usize>,
}

pub(crate) fn plan(data: &[u8]) -> Result<Outcome, MdfError> {
    // The identification and the header block.
    const METADATA: usize = 64 + 104;
    if data.len() < METADATA && (data.len() < 64 || IdentificationBlock::from_unfinalized_bytes(data).is_ok())
        || written_bytes(&data[..64]) == 0
    {
        return Err(MdfError::InvalidFile(format!(
            "the recording was never written to the file, which has {} bytes and no complete header",
            data.len()
        )));
    }
    let (id, finished) = IdentificationBlock::from_unfinalized_bytes(data)?;
    let policy = Policy {
        finished,
        own: id.program_identifier.starts_with("mf4-rs"),
        flags: id.standard_unfinalized_flags,
    };
    if !finished {
        if id.version_number < 410 {
            return Err(MdfError::Unsupported(
                "the file was not finalized, and what is missing in an MDF 4.00 file is not known".to_string(),
            ));
        }
        check_flags(id.standard_unfinalized_flags, id.custom_unfinalized_flags)?;
    }
    let mut repair = Repair {
        data,
        policy,
        streams: Vec::new(),
        groups: Vec::new(),
        mixed: Vec::new(),
        data_groups: Vec::new(),
        other_records: 0,
        left_out: false,
        unsupported: None,
        longest: MAX_DT_LENGTH,
        blocked: BTreeMap::new(),
        links: data.len() as u64 / 8,
        metadata: HashMap::new(),
        named: HashSet::new(),
        rewritten: HashMap::new(),
        without_text: 0,
        patches: Vec::new(),
        written: HashSet::new(),
    };
    let complete = repair.read_groups()?;
    let needed = repair.mark_open_groups() || !complete;
    if !needed && finished {
        return Ok(repair.unchanged());
    }
    if let Some(reason) = repair.unsupported {
        return Err(MdfError::Unsupported(format!(
            "the file was not finalized or is damaged, and completing it is not supported for {reason}"
        )));
    }
    repair.run()
}

/// Refuse a file that is unfinished in a way that is not handled.
fn check_flags(standard: u16, custom: u16) -> Result<(), MdfError> {
    let reason = match standard & !(CYCLE_COUNTERS | LAST_DT_LENGTH | LAST_DL | TEXT_GROUP_SIZES) {
        0 if custom == 0 => return Ok(()),
        0 => "in a way only the program that wrote it knows (custom flags)",
        other => match other.trailing_zeros() {
            1 => "in the record counts of its sample reductions",
            3 => "in its sample reduction data (last ##RD block)",
            6 => "in the offsets of its variable-length values",
            _ => "in a way this version does not know",
        },
    };
    Err(MdfError::Unsupported(format!(
        "the file was not finalized, and completing one that is unfinished {reason} is not supported: flags {standard:#x}, custom flags {custom:#x}"
    )))
}

/// Bytes up to and including the last one that is not zero. A preallocated
/// file can end in gigabytes of zeros, so whole pages are compared.
fn written_bytes(bytes: &[u8]) -> u64 {
    const PAGE: usize = 4096;
    let mut end = bytes.len();
    while end > 0 {
        let start = (end - 1) / PAGE * PAGE;
        let page = &bytes[start..end];
        if page.iter().fold(0, |all, b| all | b) != 0 {
            return (start + page.iter().rposition(|&b| b != 0).unwrap_or(0) + 1) as u64;
        }
        end = start;
    }
    0
}

/// Length of the complete `[u32 length][value]` entries at the start of `bytes`.
fn whole_entries(bytes: &[u8]) -> u64 {
    let mut end = 0;
    while let Some(length) = bytes.get(end..end + 4) {
        let length = u32::from_le_bytes(length.try_into().expect("4 bytes")) as usize;
        match (end + 4).checked_add(length).filter(|&next| next <= bytes.len()) {
            Some(next) => end = next,
            None => break,
        }
    }
    end as u64
}

impl<'a> Repair<'a> {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    /// The header of the block at `addr`, or `None` where there cannot be one:
    /// outside the file, or in zeros the system never replaced.
    fn header(&self, addr: u64) -> Option<BlockHeader> {
        let bytes = slice_at(self.data, addr, 24).ok()?;
        if addr < FIRST_BLOCK || bytes.iter().all(|&b| b == 0) {
            return None;
        }
        BlockHeader::from_bytes(bytes).ok()
    }

    /// The bytes from `addr` on if the whole block there is in the file.
    fn whole(&self, addr: u64) -> Option<&'a [u8]> {
        let header = self.header(addr)?;
        slice_at(self.data, addr, header.block_len.max(24)).ok()?;
        bytes_from(self.data, addr, 24).ok()
    }

    fn charge_links(&mut self, count: u64) -> Result<(), MdfError> {
        self.links = self.links.checked_sub(count).ok_or_else(|| {
            MdfError::InvalidFile("the file has more links than fit in it: its blocks overlap".to_string())
        })?;
        Ok(())
    }

    /// Read the groups and what they list. `false`: the file ends inside the
    /// metadata of a group, which is left out with everything behind it.
    fn read_groups(&mut self) -> Result<bool, MdfError> {
        let header = HeaderBlock::from_bytes(bytes_from(self.data, FIRST_BLOCK, 104)?)?;
        let mut limits = WalkLimits::new(self.size());
        let list = limits.start_list();
        let mut addr = header.first_dg_addr;
        while addr != 0 {
            limits.visit(list, addr, "data group")?;
            let start = (addr, self.groups.len(), self.streams.len());
            let Some(next) = self.read_group(addr, &mut limits)? else {
                self.leave_out_from(self.data_groups.len())?;
                return Ok(false);
            };
            self.data_groups.push(start);
            addr = next;
        }
        Ok(true)
    }

    /// Leave out data group number `position` and those behind it, whose
    /// metadata is not completely in the file. The writer adds a group behind
    /// everything else, so none of its records can be there either.
    fn leave_out_from(&mut self, position: usize) -> Result<(), MdfError> {
        if position == 0 || !self.policy.own {
            return Err(MdfError::InvalidFile(
                "the file ends inside its metadata, so its groups are not known".to_string(),
            ));
        }
        if let Some(&(_, groups, streams)) = self.data_groups.get(position) {
            self.groups.truncate(groups);
            self.streams.truncate(streams);
            self.data_groups.truncate(position);
        }
        self.left_out = true;
        self.patches.push((self.data_groups[position - 1].0 + DG_NEXT_LINK, 0));
        Ok(())
    }

    /// Read the data group at `addr` and return the link to the next one, or
    /// `None` when its blocks are not completely in the file.
    fn read_group(&mut self, addr: u64, limits: &mut WalkLimits) -> Result<Option<u64>, MdfError> {
        let Some(bytes) = self.whole(addr) else {
            return Ok(None);
        };
        let dg = DataGroupBlock::from_bytes(bytes)?;
        let mut channel_groups = Vec::new();
        let list = limits.start_list();
        let mut next = dg.first_cg_addr;
        while next != 0 {
            limits.visit(list, next, "channel group")?;
            let Some(bytes) = self.whole(next) else {
                return Ok(None);
            };
            let cg = ChannelGroupBlock::from_bytes(bytes)?;
            let after = cg.next_cg_addr;
            channel_groups.push((next, cg));
            next = after;
        }
        let count = channel_groups.len();
        if count > 1 && dg.record_id_len > 0 {
            return self.read_mixed(addr, &dg, channel_groups, limits);
        }
        if count != 1 {
            if count > 1 && dg.data_block_addr != 0 {
                self.unsupported = Some("a data group with several channel groups and no record ids");
            }
            let cycles = channel_groups.iter().map(|(_, cg)| cg.cycles_nr);
            self.other_records = cycles.fold(self.other_records, u64::saturating_add);
            return Ok(Some(dg.next_dg_addr));
        }
        let (cg_addr, cg) = channel_groups.remove(0);
        if cg.flags & CG_FLAG_REMOTE_MASTER != 0 {
            self.unsupported = Some("a column-oriented file (its groups share a master channel)");
        }

        let Some(texts) = self.text_channels(&cg, limits)? else {
            return Ok(None);
        };
        let record_size =
            u64::from(dg.record_id_len) + u64::from(cg.samples_byte_nr) + u64::from(cg.invalidation_bytes_nr);
        self.longest = self.longest.max(record_size + 24);
        let stream = self.add_stream(addr + DG_DATA_LINK, dg.data_block_addr, Some(record_size))?;
        let mut channels = Vec::with_capacity(texts.len());
        for (addr, block) in texts {
            let values = Values::Stream(self.add_stream(addr + CN_DATA_LINK, block.data, None)?);
            channels.push(TextChannel {
                addr,
                block,
                values,
                lost: false,
            });
        }
        self.groups.push(Group {
            cg_addr,
            block: cg,
            id_len: dg.record_id_len,
            stream,
            mixed: None,
            texts: channels,
            open: false,
        });
        Ok(Some(dg.next_dg_addr))
    }

    /// The text channels of `cg` with their addresses, also those in
    /// structures; `None` when a channel is not completely in the file.
    fn text_channels(
        &self,
        cg: &ChannelGroupBlock,
        limits: &mut WalkLimits,
    ) -> Result<Option<Vec<(u64, ChannelBlock)>>, MdfError> {
        let mut texts = Vec::new();
        let mut lists = ChannelLists::new(cg.first_ch_addr, limits);
        while let Some(addr) = lists.next(limits)? {
            let Some(bytes) = self.whole(addr) else {
                return Ok(None);
            };
            let block = ChannelBlock::from_bytes(bytes)?;
            limits.channel(&block)?;
            let members = self.header(block.component_addr).is_some_and(|h| h.id == "##CN");
            lists.found(&block, members, limits)?;
            if block.channel_type == 1 {
                texts.push((addr, block));
            }
        }
        Ok(Some(texts))
    }

    /// [`read_group`](Self::read_group) for the unsorted data group `dg`.
    fn read_mixed(
        &mut self,
        addr: u64,
        dg: &DataGroupBlock,
        channel_groups: Vec<(u64, ChannelGroupBlock)>,
        limits: &mut WalkLimits,
    ) -> Result<Option<u64>, MdfError> {
        if self.policy.own {
            self.unsupported = Some("an unsorted file that claims to be written by mf4-rs");
        }
        let stream = self.add_stream(addr + DG_DATA_LINK, dg.data_block_addr, Some(1))?;
        self.streams[stream].mixed = true;
        let is_text = |cg: &ChannelGroupBlock| cg.flags & CG_FLAG_VLSD != 0;
        let framed = channel_groups.iter().map(|(_, cg)| {
            let size = u64::from(cg.samples_byte_nr) + u64::from(cg.invalidation_bytes_nr);
            (cg.record_id, size, is_text(cg))
        });
        let mixed = self.mixed.len();
        self.mixed.push(Mixed {
            addr,
            id_len: dg.record_id_len,
            stream,
            framed: framed.collect(),
            open: false,
            places: None,
        });
        let text_groups: HashMap<u64, usize> = (channel_groups.iter().enumerate())
            .filter(|(_, (_, cg))| is_text(cg))
            .map(|(position, &(addr, _))| (addr, position))
            .collect();
        for (position, (cg_addr, cg)) in channel_groups.into_iter().enumerate() {
            if is_text(&cg) {
                continue;
            }
            let Some(channels) = self.text_channels(&cg, limits)? else {
                return Ok(None);
            };
            let mut texts = Vec::with_capacity(channels.len());
            for (addr, block) in channels {
                let values = match text_groups.get(&block.data) {
                    Some(&position) => Values::Group(position),
                    None => Values::Stream(self.add_stream(addr + CN_DATA_LINK, block.data, None)?),
                };
                texts.push(TextChannel {
                    addr,
                    block,
                    values,
                    lost: false,
                });
            }
            self.groups.push(Group {
                cg_addr,
                block: cg,
                id_len: dg.record_id_len,
                stream,
                mixed: Some((mixed, position)),
                texts,
                open: false,
            });
        }
        Ok(Some(dg.next_dg_addr))
    }

    /// Follow the link at `link` to the data blocks at `target`, as far as they
    /// are in the file. `record_size` is `None` for signal data.
    fn add_stream(&mut self, link: u64, target: u64, record_size: Option<u64>) -> Result<usize, MdfError> {
        let signal = record_size.is_none();
        let mut stream = Stream {
            link,
            target,
            signal,
            record_size: record_size.unwrap_or(0),
            mixed: false,
            blocks: Vec::new(),
            len: 0,
            listed: Vec::new(),
            lists: Vec::new(),
            nil: false,
            cut: false,
            refused: Vec::new(),
            takes: false,
            blocked: false,
        };
        let mut seen = HashSet::new();
        let mut next = target;
        while next != 0 && !stream.cut {
            if !seen.insert(next) {
                return Err(MdfError::BlockLinkError(format!(
                    "cycle detected in data block chain at address {next:#x}"
                )));
            }
            let Some(header) = self.header(next) else {
                stream.cut = true;
                break;
            };
            match header.id.as_str() {
                "##DL" | "##HL" | "##LD" => {
                    let Some(bytes) = self.whole(next) else {
                        stream.cut = true;
                        break;
                    };
                    self.charge_links(header.links_nr)?;
                    stream.lists.push(next);
                    next = match header.id.as_str() {
                        "##HL" => HeaderListBlock::from_bytes(bytes)?.first_dl,
                        "##DL" => {
                            let list = DataListBlock::from_bytes(bytes)?;
                            self.add_listed(&mut stream, &list.data_links)?;
                            list.next
                        }
                        _ => {
                            self.unsupported = Some("a group stored as an ##LD list (MDF 4.2)");
                            let list = ListDataBlock::from_bytes(bytes)?;
                            let blocks = list.data_links.iter().chain(&list.invalidation_links);
                            stream.cut |= blocks.filter(|&&b| b != 0).any(|&b| self.whole(b).is_none());
                            list.next
                        }
                    };
                }
                _ => {
                    self.add_listed(&mut stream, &[next])?;
                    next = 0;
                }
            }
        }
        stream.listed = stream.blocks.clone();
        self.streams.push(stream);
        Ok(self.streams.len() - 1)
    }

    /// Append the blocks at `links` to `stream`, up to the first that is not
    /// or not completely in the file.
    fn add_listed(&mut self, stream: &mut Stream, links: &[u64]) -> Result<(), MdfError> {
        for (i, &link) in links.iter().enumerate() {
            if link == 0 {
                stream.nil = true;
                continue;
            }
            let block = self.data_block(link, stream.signal)?;
            stream.cut = block.as_ref().is_none_or(|b| b.cut);
            stream.blocks.extend(block);
            if stream.cut {
                stream.refused = links[i..].to_vec();
                break;
            }
        }
        Ok(())
    }

    /// The data block at `addr`: of records, or of signal data. `None` when it
    /// is not in the file, or is a compressed one that is cut off.
    fn data_block(&self, addr: u64, signal: bool) -> Result<Option<Block>, MdfError> {
        let Some(header) = self.header(addr) else {
            return Ok(None);
        };
        let ids: &[&str] = if signal { &["##SD"] } else { &["##DT", "##DV"] };
        if header.id == "##DZ" {
            let Some(bytes) = self.whole(addr) else {
                return Ok(None);
            };
            let info = DzInfo::from_bytes(bytes)?;
            info.expect_org(ids)?;
            return Ok(Some(Block {
                addr,
                len: info.org_data_length,
                zip: Some(info.zip_type),
                cut: false,
            }));
        }
        if !ids.contains(&header.id.as_str()) {
            return Err(MdfError::BlockIDError {
                actual: header.id,
                expected: ids.join(" / "),
            });
        }
        // Whoever leaves the last length open may write anything there.
        let open = self.policy.flags & LAST_DT_LENGTH != 0 && !signal;
        let len = match header.block_len.checked_sub(24) {
            Some(len) => len,
            None if open => 0,
            None => {
                return Err(MdfError::InvalidFile(format!(
                    "{} block at {addr:#x} declares {} bytes, less than its own header",
                    header.id, header.block_len
                )));
            }
        };
        let available = self.size() - addr - 24;
        Ok(Some(Block {
            addr,
            len: len.min(available),
            zip: None,
            cut: len > available,
        }))
    }

    /// Mark the groups to repair and return whether there are any.
    fn mark_open_groups(&mut self) -> bool {
        let Policy { finished, own, flags } = self.policy;
        for group in &mut self.groups {
            let data = &self.streams[group.stream];
            // Up to version 7.0.0 the writer marked every file as finished at
            // once, and linked the first block and counted at the end.
            let unlisted = own
                && group.block.cycles_nr == 0
                && data.record_size > 0
                && data.lists.is_empty()
                && data.blocks.len() == 1;
            let cut = |s: &Stream| s.cut && s.target >= FIRST_BLOCK;
            let texts = || group.texts.iter().filter_map(|t| t.values.stream());
            let texts_cut = texts().any(|t| cut(&self.streams[t]));
            group.open = !finished || unlisted || data.cut || texts_cut;
            let takes = |s: &Stream| match finished {
                true => own && (s.cut || (s.signal && s.target == 0) || (!s.signal && unlisted)),
                false => own || (flags & LAST_DL != 0 && !s.lists.is_empty()),
            };
            for s in std::iter::once(group.stream).chain(texts()) {
                self.streams[s].takes = group.open && takes(&self.streams[s]);
            }
        }
        for group in self.groups.iter().filter(|g| g.open) {
            if let Some((mixed, _)) = group.mixed {
                self.mixed[mixed].open = true;
            }
        }
        self.groups.iter().any(|g| g.open)
    }

    /// Whole records the input lists for `group`, if it stores any bytes.
    fn listed_records(&self, group: &Group) -> Option<u64> {
        if group.mixed.is_some() {
            return None;
        }
        let data = &self.streams[group.stream];
        total_len(&data.listed).checked_div(data.record_size)
    }

    fn unchanged(&self) -> Outcome {
        let records = |g| self.listed_records(g).unwrap_or(g.block.cycles_nr);
        let report = RepairReport {
            records: (self.groups.iter()).fold(self.other_records, |n, g| n.saturating_add(records(g))),
            ..Default::default()
        };
        Outcome {
            report,
            changes: None,
            unsorted: !self.mixed.is_empty(),
        }
    }

    fn run(mut self) -> Result<Outcome, MdfError> {
        self.read_metadata()?;
        // A text channel that never got a data block has a link to nowhere.
        for group in &mut self.groups {
            let mut texts = group.texts.iter().filter_map(|t| t.values.stream());
            group.open |= texts.any(|t| self.streams[t].cut);
        }
        let mut owners = Owners::default();
        for (i, stream) in self.streams.iter().enumerate() {
            for block in &stream.blocks {
                if owners.of.insert(block.addr, i).is_some() {
                    return Err(MdfError::InvalidFile(format!(
                        "the data block at {:#x} is listed twice",
                        block.addr
                    )));
                }
            }
        }
        let mut found = self.find_blocks();
        self.settle_listed(&mut found);
        for (i, stream) in self.streams.iter().enumerate().filter(|(_, s)| s.takes) {
            let same = owners.by_len.entry((stream.signal, stream.len)).or_default();
            same.streams.push(i);
        }
        self.assign_listed(&found, &mut owners);
        self.assign_others(&found, &mut owners);
        self.adjust_ends(&found)?;
        for m in 0..self.mixed.len() {
            if self.mixed[m].open {
                self.locate_mixed(m)?;
            }
        }

        let mut report = RepairReport {
            records: self.other_records,
            ..Default::default()
        };
        let mut counts = Vec::with_capacity(self.groups.len());
        for g in 0..self.groups.len() {
            let Group {
                stream, open, mixed, ..
            } = self.groups[g];
            let records = match self.streams[stream].record_size {
                0 => self.groups[g].block.cycles_nr,
                _ if !open && mixed.is_some() => self.groups[g].block.cycles_nr,
                size if !open => total_len(&self.streams[stream].blocks) / size,
                _ => self.finish_records(g, &mut report.lost_channels)?,
            };
            report.records = report.records.saturating_add(records);
            if let (true, Some(listed)) = (open, self.listed_records(&self.groups[g])) {
                report.recovered_records += records.saturating_sub(listed);
            }
            if let (true, Some((mixed, position))) = (open, mixed) {
                report.recovered_records += records.saturating_sub(self.listed_mixed(mixed, position)?);
            }
            counts.push(records);
        }

        let (kept, dropped) = self.kept_bytes(&found);
        report.dropped_bytes = dropped.saturating_add(self.without_text);
        let mut changes = Changes {
            kept,
            ..Default::default()
        };
        for (group, records) in std::mem::take(&mut self.groups).iter().zip(counts) {
            if group.open {
                self.write_group(group, records, &mut changes)?;
            }
        }
        for mixed in &mut self.mixed {
            if let Some(places) = mixed.places.take() {
                changes.places.insert(mixed.addr, places);
            }
        }
        for &(position, value) in &self.patches {
            changes.patch(position, value);
        }
        if self.policy.finished && changes.patches.is_empty() && changes.appended.is_empty() {
            // E.g. a finished file with an empty group.
            report.dropped_bytes = 0;
            return Ok(Outcome {
                report,
                changes: None,
                unsorted: !self.mixed.is_empty(),
            });
        }
        // A group without records looks like one of a crashed file. In the
        // finished one it must not, or a second repair would give it the blocks
        // that this one could not assign.
        for stream in &self.streams {
            if self.policy.own && stream.takes && stream.target != 0 && total_len(&stream.blocks) == 0 {
                changes.patch(stream.link, 0);
            }
        }
        Ok(Outcome {
            report,
            changes: Some(changes),
            unsorted: !self.mixed.is_empty(),
        })
    }

    /// Follow all links between metadata blocks, so that every address in use
    /// is known and none leads out of the file.
    fn read_metadata(&mut self) -> Result<(), MdfError> {
        for i in 0..self.data_groups.len() {
            if !self.follow_links(self.data_groups[i].0)?.is_empty() {
                self.leave_out_from(i)?;
                break;
            }
        }
        // What belongs to the whole file (attachments, comments, events) is
        // not worth more than the records: a broken link to it is removed.
        for link in self.follow_links(FIRST_BLOCK)? {
            self.patches.push((link, 0));
        }
        Ok(())
    }

    /// Visit the metadata blocks reachable from the one at `start`; links to
    /// data and to the next data group are left out. Returns the positions of
    /// the links to blocks that are not completely in the file.
    fn follow_links(&mut self, start: u64) -> Result<Vec<u64>, MdfError> {
        let mut broken = Vec::new();
        let mut open = vec![(0, start)];
        while let Some((link, addr)) = open.pop() {
            if self.metadata.contains_key(&addr) {
                continue;
            }
            let Some(bytes) = self.whole(addr) else {
                broken.push(link);
                continue;
            };
            let header = BlockHeader::from_bytes(bytes)?;
            if !header.id.starts_with("##") {
                continue;
            }
            self.metadata.insert(addr, addr + header.block_len.max(24));
            self.charge_links(header.links_nr)?;
            let links = slice_at(bytes, 24, header.links_nr.saturating_mul(8))?;
            let is_text = header.id == "##CN" && ChannelBlock::from_bytes(bytes)?.channel_type == 1;
            for (i, target) in links.as_chunks::<8>().0.iter().enumerate() {
                let position = addr + 24 + i as u64 * 8;
                let skipped = match header.id.as_str() {
                    "##DG" => position == addr + DG_NEXT_LINK || position == addr + DG_DATA_LINK,
                    "##CN" => is_text && position == addr + CN_DATA_LINK,
                    _ => false,
                };
                let target = u64::from_le_bytes(*target);
                if target != 0 && !skipped {
                    open.push((position, target));
                }
            }
        }
        Ok(broken)
    }

    /// Walk over the blocks of the file as they lie behind each other.
    ///
    /// While this crate writes a file marked as unfinished, only the last block
    /// in it can be longer than its header says, so the lengths lead from block
    /// to block and everything behind the last header is records. Up to version
    /// 7.0.0 every open group had such a block, with a stated length of 24.
    /// Records are searched for the next header only there.
    ///
    /// Where the blocks do not follow each other in this way, the file is
    /// damaged, or records were taken for blocks. Then only what lies before
    /// the last block that is known from a link is used.
    fn find_blocks(&self) -> Found {
        let mut found = Found::default();
        found.starts.extend(self.metadata.keys());
        for stream in &self.streams {
            found.starts.extend(stream.blocks.iter().map(|b| b.addr));
            found.starts.extend(&stream.lists);
        }
        found.written = written_bytes(self.data);
        let Policy { own, finished, .. } = self.policy;
        let last_listed = self.streams.iter().flat_map(|s| &s.blocks).map(|b| b.addr).max();
        let mut position = match (own, last_listed) {
            (true, _) => FIRST_BLOCK,
            (false, Some(last)) if self.streams.iter().any(|s| s.takes) => last,
            _ => return found,
        };
        let one_open = !self.left_out && self.groups.iter().filter(|g| g.open).count() == 1;
        let only_group = own && !finished && one_open && self.groups.iter().all(|g| g.texts.is_empty());
        // The last block that a link leads to, as far as the walk got.
        let mut known = 0;
        // The block before `position`, if it is one that can be open.
        let mut before = None;
        // Metadata behind records that nothing refers to.
        let mut stray = false;
        // From here on there are only blocks without data.
        let mut unused = false;
        while position < self.size() {
            if self.is_start_of_header(position) {
                found.starts.insert(position);
                break;
            }
            let next = found.next(position);
            let limit = next.unwrap_or(self.size());
            let is_known = found.starts.contains(&position);
            let block = self.block_here(position, is_known);
            // The writer lists a block of its only group before it starts it.
            let only_records = only_group && before.is_some() && !is_known;
            let block = block.filter(|&(id, end)| {
                let holds_records = is_data(&id) && end > position + 24;
                next.is_none_or(|next| end <= next)
                    && !(own && stray && holds_records && !is_known)
                    && !(only_records && is_data(&id))
            });
            let Some((id, end)) = block else {
                let rest = &self.data[position as usize..limit as usize];
                if let (true, false, None, Some(addr)) = (own, finished, next, before) {
                    let records = &self.data[addr as usize + 24..];
                    found.open.insert(addr, open_end(records, true));
                } else if own && (next.is_some() || written_bytes(rest) > 0) {
                    found.forget_behind(known);
                }
                (position, before) = (limit, None);
                continue;
            };
            found.starts.insert(position);
            if is_known {
                (known, stray) = (position, false);
            }
            if is_data(&id) {
                found.data.push(position);
            } else {
                match &id {
                    b"##DL" => found.lists.push(position),
                    b"##HL" => {}
                    _ => stray |= !is_known && !found.data.is_empty(),
                }
                if end <= self.size() {
                    found.other.push((position, end));
                }
            }
            let empty = &id == b"##DT" && end == position + 24;
            before = (&id == b"##DT" && (is_known || empty)).then_some(position);
            if own && finished && empty {
                let header = self.find_header(end, limit);
                // With one open group, only blocks without data can follow.
                // The next block of the group itself starts when this one has got
                // its length.
                let last = next.is_none() && one_open;
                let ends_with_block = |at| self.is_start_of_header(at) && self.data[at as usize..].starts_with(b"##DT");
                unused = unused || (last && header.is_some_and(|at| !ends_with_block(at) && self.only_unused(at)));
                let all = last && !unused;
                let at = header.filter(|_| !all).unwrap_or(limit);
                if at > end {
                    let records = &self.data[end as usize..at as usize];
                    // A few bytes at the end may be a header or records.
                    let at_end = at == self.size() || self.is_start_of_header(at);
                    found.open.insert(position, open_end(records, at_end));
                }
                position = at;
                continue;
            }
            position = end.next_multiple_of(8);
        }
        found
    }

    /// Id and end of the block at `position`, if there is one. If no link leads
    /// there (`known`), all fields must fit the kind of block.
    fn block_here(&self, position: u64, known: bool) -> Option<([u8; 4], u64)> {
        let bytes = slice_at(self.data, position, 24).ok()?;
        let header = BlockHeader::from_bytes(bytes).ok()?;
        let id: [u8; 4] = bytes[..4].try_into().expect("4 bytes");
        let length = match self.policy.flags & LAST_DT_LENGTH != 0 && &id == b"##DT" {
            true => header.block_len.max(24),
            false => header.block_len,
        };
        let links = header.links_nr.checked_mul(8)?.checked_add(24)?;
        // An end that cannot be rounded up is none.
        let end = position.checked_add(length).filter(|&end| end < u64::MAX - 8)?;
        (id.starts_with(b"##") && links <= length && (known || self.is_header(position))).then_some((id, end))
    }

    /// Whether nothing but blocks without data follows from `position` on:
    /// those that the writer replaced, or metadata that is not linked yet.
    fn only_unused(&self, mut position: u64) -> bool {
        while position < self.size() && !self.is_start_of_header(position) {
            match self.block_here(position, false) {
                Some((id, end)) if !is_data(&id) || end == position + 24 => {
                    position = end.next_multiple_of(8);
                }
                _ => return written_bytes(&self.data[position as usize..]) == 0,
            }
        }
        true
    }

    /// The first block header in `[from, to)`, where records of a file of
    /// version 7.0.0 or earlier should be.
    fn find_header(&self, from: u64, to: u64) -> Option<u64> {
        let words = self.data.get(from as usize..to as usize)?.chunks(8);
        let starts = words
            .enumerate()
            .filter(|(_, word)| word.starts_with(b"##") || word.len() < 8);
        (starts.map(|(i, _)| from + i as u64 * 8)).find(|&at| self.is_start_of_header(at) || self.is_header(at))
    }

    fn is_header(&self, at: u64) -> bool {
        let Ok(header) = slice_at(self.data, at, 24).and_then(BlockHeader::from_bytes) else {
            return false;
        };
        let BlockHeader {
            block_len, links_nr, ..
        } = header;
        let data = block_len.saturating_sub(links_nr.saturating_mul(8).saturating_add(24));
        header.reserved0 == 0
            && BLOCK_IDS.iter().any(|id| *id == header.id.as_bytes())
            && match header.id.as_str() {
                "##DT" | "##DV" => links_nr == 0 && (24..=self.longest).contains(&block_len),
                "##SD" | "##DZ" => links_nr == 0 && (24..=1 << 33).contains(&block_len),
                "##DL" => links_nr > 1 && (16..=links_nr.saturating_mul(8).saturating_add(8)).contains(&data),
                _ => links_nr <= 1 << 16 && block_len <= 1 << 32 && data > 0,
            }
    }

    /// Whether the file ends at `position` with an incomplete block header.
    fn is_start_of_header(&self, position: u64) -> bool {
        let rest = &self.data[(position as usize).min(self.data.len())..];
        let start = &rest[..rest.len().min(8)];
        let matches = |id: &&[u8; 4]| id.iter().chain(&[0; 4]).take(start.len()).eq(start);
        (1..24).contains(&rest.len()) && BLOCK_IDS.iter().any(matches)
    }

    /// The block that [`find_blocks`](Self::find_blocks) found at `addr`, or
    /// `None` if it is unusable.
    fn candidate(&self, addr: u64, found: &Found) -> Option<Candidate> {
        let header = self.header(addr)?;
        let candidate = |signal, columns| {
            let mut block = self.data_block(addr, signal).ok()??;
            let declared = match block.zip {
                Some(_) => block.len,
                None => header.block_len.saturating_sub(24),
            };
            let mut open = found.open.get(&addr).copied();
            // Zeros at the end of the file were never written.
            let written = found.written.saturating_sub(addr + 24);
            if self.policy.own && block.zip.is_none() && open.is_none() && written < block.len {
                if signal {
                    (block.len, block.cut) = (written, true);
                } else {
                    let room = std::mem::take(&mut block.len);
                    let at_end = true;
                    open = Some(OpenEnd { room, written, at_end });
                }
            }
            let shape = Shape {
                len: block.len,
                declared,
                open,
            };
            Some(Candidate {
                block,
                signal,
                columns,
                shape,
            })
        };
        if header.id != "##DZ" {
            return candidate(header.id == "##SD", None);
        }
        let info = DzInfo::from_bytes(self.whole(addr)?).ok()?;
        // Records are transposed by their size.
        let transposed = info.zip_type == ZIP_TYPE_TRANSPOSE_DEFLATE;
        let columns = transposed.then_some(u64::from(info.zip_parameter));
        // The header of a block may be on the disk, and its data not.
        candidate(info.org_block_id() == "##SD", columns).filter(|c| inflates(self.data, &c.block))
    }

    /// Give the listed blocks that are still open their real lengths.
    fn settle_listed(&mut self, found: &mut Found) {
        let Policy { own, finished, .. } = self.policy;
        let mut doubtful = None;
        for stream in &mut self.streams {
            if own && stream.takes && !stream.signal {
                for block in &mut stream.blocks {
                    let Some(&open) = found.open.get(&block.addr) else {
                        continue;
                    };
                    let shape = Shape {
                        len: block.len,
                        declared: block.len,
                        open: Some(open),
                    };
                    block.len = shape.records_len(stream.record_size).unwrap_or_else(|| {
                        // What ends the block is no block, but part of a record.
                        doubtful = Some(doubtful.unwrap_or(block.addr).min(block.addr));
                        open.room - open.room % stream.record_size.max(1)
                    });
                }
                // Up to version 7.0.0 this block had got its length, or was
                // replaced, before another one could follow.
                let last_is_open = |b: &Block| b.len == 0 || found.open.contains_key(&b.addr);
                stream.blocked = finished && !stream.cut && stream.blocks.last().is_some_and(last_is_open);
            }
            stream.len = total_len(&stream.blocks);
        }
        for i in 0..self.streams.len() {
            if self.streams[i].blocked {
                self.block(i);
            }
        }
        if let Some(position) = doubtful {
            found.forget_behind(position);
        }
    }

    /// The length `candidate` has as the next block of stream `i`, if it can be
    /// that.
    fn fits(&self, i: usize, candidate: &Candidate) -> Option<u64> {
        let stream = &self.streams[i];
        if !stream.takes || stream.signal != candidate.signal || candidate.block.addr <= stream.last() {
            return None;
        }
        self.len_in(stream, candidate)
    }

    fn len_in(&self, stream: &Stream, candidate: &Candidate) -> Option<u64> {
        match stream.signal || !self.policy.own {
            true => Some(candidate.block.len),
            false => candidate.shape.records_len(stream.record_size),
        }
    }

    /// Add nothing more to stream `i`. From now on its real length is not known.
    fn block(&mut self, i: usize) {
        let stream = &mut self.streams[i];
        stream.blocked = true;
        let shortest = self
            .blocked
            .entry((stream.signal, stream.record_size))
            .or_insert(u64::MAX);
        *shortest = stream.len.min(*shortest);
    }

    /// Append `candidate` to stream `i`, with `len` bytes.
    fn assign(&mut self, i: usize, candidate: Candidate, len: u64, owners: &mut Owners) {
        let stream = &mut self.streams[i];
        let before = (stream.signal, stream.len);
        owners.of.insert(candidate.block.addr, i);
        stream.blocks.push(Block { len, ..candidate.block });
        stream.len = stream.len.saturating_add(len);
        let is_open = candidate.shape.open.is_some();
        if let Some(same) = owners.by_len.get_mut(&before) {
            same.streams.retain(|&other| other != i);
        }
        let same = owners.by_len.entry((stream.signal, stream.len)).or_default();
        same.streams.push(i);
        same.hopeless.clear();
        if is_open {
            self.block(i);
        }
    }

    /// Assign the blocks named by lists that are in the file, but were not
    /// linked any more. A list belongs to the stream that has its other blocks,
    /// or whose length is the offset it gives for the first new one.
    fn assign_listed(&mut self, found: &Found, owners: &mut Owners) {
        let linked: HashSet<u64> = self.streams.iter().flat_map(|s| s.lists.iter().copied()).collect();
        let refused: HashSet<u64> = self.streams.iter().flat_map(|s| s.refused.iter().copied()).collect();
        let data: HashSet<u64> = found.data.iter().copied().collect();
        // Lists that a list of a stream continues with.
        let mut continued: HashMap<u64, usize> = HashMap::new();
        for &addr in found.lists.iter().filter(|a| !linked.contains(a)) {
            let Some(Ok(list)) = self.whole(addr).map(DataListBlock::from_bytes) else {
                continue;
            };
            let offsets: Vec<u64> = match (list.offsets, list.data_block_len) {
                (Some(offsets), _) => offsets,
                (None, len) => (0..list.data_links.len() as u64)
                    .map(|i| i.saturating_mul(len.unwrap_or(0)))
                    .collect(),
            };
            let named: Vec<(u64, u64)> = (list.data_links.iter().copied().zip(offsets))
                .filter(|(link, _)| *link != 0)
                .collect();
            let known = named.iter().find_map(|(link, _)| owners.of.get(link)).copied();
            let owner = known.or_else(|| continued.get(&addr).copied()).or_else(|| {
                let &(link, offset) = (named.first()).filter(|(l, _)| data.contains(l) && !self.named.contains(l))?;
                let candidate = self.candidate(link, found)?;
                self.owner_at(&candidate, offset, owners)
            });
            for (link, offset) in named {
                self.named.insert(link);
                let Some(owner) = owner else { continue };
                if owners.of.get(&link) == Some(&owner) {
                    continue;
                }
                let free = data.contains(&link) && !refused.contains(&link) && !owners.of.contains_key(&link);
                let stream = &self.streams[owner];
                let next = match free && !stream.blocked && offset == stream.len {
                    true => self.candidate(link, found),
                    false => None,
                };
                match next.and_then(|next| Some((self.fits(owner, &next)?, next))) {
                    Some((len, next)) => self.assign(owner, next, len, owners),
                    // The rest would leave a hole.
                    None => self.block(owner),
                }
            }
            if let Some(owner) = owner
                && list.next != 0
            {
                continued.insert(list.next, owner);
            }
        }
        self.named.extend(refused);
    }

    /// The one stream of length `offset` that can continue with `candidate`. If
    /// there may be several, nothing can be added to any of them from here on.
    fn owner_at(&mut self, candidate: &Candidate, offset: u64, owners: &mut Owners) -> Option<usize> {
        let key = (candidate.shape, candidate.columns);
        let same = owners.by_len.entry((candidate.signal, offset)).or_default();
        if same.hopeless.contains(&key) {
            return None;
        }
        let signal = candidate.signal;
        let fits = |size: u64| {
            (signal || !self.policy.own || candidate.shape.records_len(size).is_some())
                && (signal || candidate.columns.is_none_or(|columns| columns == size))
        };
        let fitting = same.streams.iter().copied();
        let fitting: Vec<usize> = fitting.filter(|&i| fits(self.streams[i].record_size)).collect();
        // A stream may have got longer by blocks that were not assigned.
        let hidden = (self.blocked.iter()).any(|(&(s, size), &len)| s == signal && len <= offset && fits(size));
        match fitting[..] {
            [only] if !hidden && self.streams[only].last() < candidate.block.addr => return Some(only),
            // Of a stream that has other blocks, which are not known.
            [] if !hidden => (0..self.streams.len()).for_each(|i| self.block(i)),
            _ => fitting.iter().for_each(|&i| self.block(i)),
        }
        same.hopeless.insert(key);
        None
    }

    /// Assign the remaining blocks where only one stream can own them.
    fn assign_others(&mut self, found: &Found, owners: &mut Owners) {
        let mut classes: BTreeMap<(bool, u64), Vec<usize>> = BTreeMap::new();
        for (i, stream) in self.streams.iter().enumerate().filter(|(_, s)| s.takes) {
            classes.entry((stream.signal, stream.record_size)).or_default().push(i);
        }
        let classes = classes.into_iter().map(|((signal, size), mut streams)| {
            streams.sort_by_key(|&i| self.streams[i].last());
            let class = SizeClass {
                size,
                streams,
                before: 0,
                blocked: false,
            };
            (signal, class)
        });
        let (mut signals, mut records) = (Vec::new(), Vec::new());
        classes.for_each(|(signal, class)| match signal {
            true => signals.push(class),
            false => records.push(class),
        });
        // Which of the classes fit a shape.
        let mut fitting: HashMap<(bool, Shape), Vec<usize>> = HashMap::new();
        for &addr in &found.data {
            if owners.of.contains_key(&addr) || self.named.contains(&addr) {
                continue;
            }
            let Some(candidate) = self.candidate(addr, found) else {
                // Whose data is missing here is not known.
                return;
            };
            let Candidate { signal, shape, .. } = candidate;
            if shape.open.map_or(shape.declared, |open| open.written) == 0 {
                continue; // Replaced by a later one.
            }
            let classes = if signal { &mut signals } else { &mut records };
            let fitting = fitting.entry((signal, shape)).or_insert_with(|| {
                let fits = |class: &SizeClass| signal || !self.policy.own || shape.records_len(class.size).is_some();
                (0..classes.len()).filter(|&c| fits(&classes[c])).collect()
            });
            let sized = fitting
                .iter()
                .copied()
                .find(|&c| candidate.columns == Some(classes[c].size));
            let fitting = match &sized {
                Some(sized) => std::slice::from_ref(sized),
                None => &fitting[..],
            };
            let mut owner = None;
            let mut count = 0;
            for &c in fitting {
                let class = &mut classes[c];
                let behind = class.streams[class.before..].iter();
                class.before += behind.take_while(|&&i| self.streams[i].last() < addr).count();
                count += class.before;
                if class.before > 0 {
                    owner = Some(class.streams[0]);
                }
            }
            match owner {
                // Its records are none of this file's groups', so this is no
                // block, and neither may the ones behind it be.
                None => return,
                Some(owner) if count == 1 => {
                    if let (false, Some(len)) = (self.streams[owner].blocked, self.fits(owner, &candidate)) {
                        self.assign(owner, candidate, len, owners);
                    }
                }
                // It may be of any of them.
                Some(_) => {
                    for &c in fitting {
                        if !std::mem::replace(&mut classes[c].blocked, true) {
                            classes[c].streams.iter().for_each(|&i| self.block(i));
                        }
                    }
                }
            }
        }
    }

    /// Correct the last block of every stream: the file may end before it, or
    /// more may have been written to it than was published.
    fn adjust_ends(&mut self, found: &Found) -> Result<(), MdfError> {
        let Policy { finished, own, flags } = self.policy;
        let data = self.data;
        for stream in &mut self.streams {
            let limit = |addr| found.next(addr).unwrap_or(data.len() as u64);
            let last = stream.blocks.last().map(|b| b.addr);
            for block in stream.blocks.iter_mut().filter(|b| b.zip.is_none()) {
                let room = limit(block.addr).saturating_sub(block.addr + 24);
                if block.len > room {
                    // The length of the last one may be left open.
                    if own || flags & LAST_DT_LENGTH == 0 || stream.signal || Some(block.addr) != last {
                        return Err(MdfError::InvalidFile(format!(
                            "the data block at {:#x} overlaps another block",
                            block.addr
                        )));
                    }
                    block.len = room;
                }
            }
            if finished && !stream.takes {
                continue;
            }
            // The header of a compressed block can be on the disk without its data.
            while stream
                .blocks
                .last()
                .is_some_and(|b| b.zip.is_some() && !inflates(data, b))
            {
                stream.blocks.pop();
            }
            let total = total_len(&stream.blocks);
            let size = stream.record_size;
            let Some(block) = stream.blocks.last_mut().filter(|b| b.zip.is_none()) else {
                continue;
            };
            let begin = block.addr + 24;
            if stream.signal {
                if block.cut && own {
                    block.len = whole_entries(slice_at(data, begin, block.len)?);
                }
            } else if stream.mixed && flags & LAST_DT_LENGTH != 0 {
                // The records tell where they end.
                block.len = limit(block.addr).saturating_sub(begin);
            } else if size > 0 && !own && flags & LAST_DT_LENGTH != 0 {
                let behind = begin + block.len;
                let tail = slice_at(data, behind, limit(block.addr).saturating_sub(behind))?;
                let whole = (total + tail.len() as u64) / size * size;
                let used = (total + written_bytes(tail)).next_multiple_of(size).min(whole);
                block.len += used.saturating_sub(total);
            }
        }
        Ok(())
    }

    /// Find the records of each group in the unsorted data group `m`.
    fn locate_mixed(&mut self, m: usize) -> Result<(), MdfError> {
        let Mixed { id_len, stream, .. } = self.mixed[m];
        let blocks = &self.streams[stream].blocks;
        let sections = RecordSections::new(self.sections(blocks, false)?, 1);
        let total = sections.bytes();
        // Zeros at the end were never written. They may be the end of a
        // record, but no record starts there.
        let zeros = match blocks.last().filter(|b| b.zip.is_none()) {
            Some(last) => last.len - written_bytes(slice_at(self.data, last.addr + 24, last.len)?),
            None => 0,
        };
        let read = |from, to, f: Feed<'_>| sections.for_each_span(1, from, to, f);
        let places = Interleaved::locate(id_len, &self.mixed[m].framed, (total, total - zeros), read)?;
        self.shorten(stream, places.end(), false)?;
        self.mixed[m].places = Some(places);
        Ok(())
    }

    /// The records of a group in an unsorted data group that the input lists.
    fn listed_mixed(&self, m: usize, position: usize) -> Result<u64, MdfError> {
        let mixed = &self.mixed[m];
        let listed = &self.streams[mixed.stream].listed;
        let total = total_len(listed);
        match &mixed.places {
            Some(places) if total >= places.end() => return Ok(places.group(position)?.records),
            _ if total == 0 => return Ok(0),
            _ => {}
        }
        let sections = RecordSections::new(self.sections(listed, false)?, 1);
        let read = |from, to, f: Feed<'_>| sections.for_each_span(1, from, to, f);
        let places = Interleaved::locate(mixed.id_len, &mixed.framed, (total, total), read)?;
        Ok(places.group(position)?.records)
    }

    /// Decide which records of an open group are kept and cut its blocks to
    /// them. Names text channels without any text in `lost`.
    fn finish_records(&mut self, g: usize, lost: &mut Vec<String>) -> Result<u64, MdfError> {
        let group = &self.groups[g];
        let stream = &self.streams[group.stream];
        let size = stream.record_size;
        let places = group
            .mixed
            .and_then(|(m, position)| Some((self.mixed[m].places.as_ref()?, position)));
        let stored = match places {
            Some((places, position)) => places.group(position)?.records,
            None => total_len(&stream.blocks) / size,
        };
        let mut lost_here = Vec::new();
        let mut checked = Vec::new();
        for (i, text) in group.texts.iter().enumerate() {
            let invalid = text.block.flags & CN_FLAG_ALL_INVALID != 0;
            let bytes = match (text.values, places) {
                (Values::Stream(stream), _) => total_len(&self.streams[stream].blocks),
                (Values::Group(position), Some((places, _))) => places.group(position)?.bytes,
                (Values::Group(_), None) => 0,
            };
            if bytes > 0 {
                if !invalid {
                    let signal = match text.values {
                        Values::Stream(stream) => {
                            let signal = self.sections(&self.streams[stream].blocks, true)?;
                            Signal::Stream(VlsdStream::from_sections(signal))
                        }
                        Values::Group(_) => Signal::Entries(bytes),
                    };
                    checked.push((&text.block, signal));
                }
            } else if stored > 0 && !invalid {
                lost.push(read_string_block(self.data, text.block.name_addr)?.unwrap_or_default());
                lost_here.push(i);
            }
        }
        let records = match (checked.is_empty(), places) {
            (true, _) => stored,
            (_, None) => self.records_with_text(group, stored, &checked)?,
            (_, Some((places, position))) => self.mixed_with_text(group, places.clone(), position, stored, &checked)?,
        };
        drop(checked);
        for i in lost_here {
            self.groups[g].texts[i].lost = true;
        }
        let Group { stream, mixed, .. } = self.groups[g];
        match mixed {
            None => self.shorten(stream, records * size, records < stored)?,
            Some((m, position)) => {
                if let Some(places) = &mut self.mixed[m].places {
                    let bytes = places.keep(position, records);
                    self.without_text = self.without_text.saturating_add(bytes);
                }
            }
        }
        Ok(records)
    }

    /// [`records_with_text`](Self::records_with_text) for the group at
    /// `position` of an unsorted data group.
    fn mixed_with_text(
        &self,
        group: &Group,
        places: Interleaved,
        position: usize,
        records: u64,
        texts: &[(&ChannelBlock, Signal)],
    ) -> Result<u64, MdfError> {
        const AT_ONCE: u64 = 1 << 12;
        let size = places.record_length(position)?;
        let blocks = self.sections(&self.streams[group.stream].blocks, false)?;
        let sections = RecordSections::mixed(blocks, size, places.into(), position)?;
        let mut end = records;
        while end > 0 {
            let from = end.saturating_sub(AT_ONCE);
            let (mut next, mut last) = (from, None);
            sections.for_each(from, end, |record| {
                next += 1;
                if has_texts(record, group, texts) {
                    last = Some(next);
                }
                Ok(())
            })?;
            if let Some(last) = last {
                return Ok(last);
            }
            end = from;
        }
        Ok(0)
    }

    /// The first `records` records of `group` without those at the end whose
    /// text is not in the signal data of one of the channels `texts`.
    fn records_with_text(
        &self,
        group: &Group,
        records: u64,
        texts: &[(&ChannelBlock, Signal)],
    ) -> Result<u64, MdfError> {
        const AT_ONCE: u64 = 1 << 16;
        let stream = &self.streams[group.stream];
        let size = stream.record_size;
        // Read from the end, a run of blocks that starts with a record at a time.
        let mut starts = Vec::with_capacity(stream.blocks.len());
        let mut position = 0u64;
        for block in &stream.blocks {
            starts.push(position);
            position = position.saturating_add(block.len);
        }
        let (mut end, mut blocks) = (records, stream.blocks.len());
        while blocks > 0 && end > 0 {
            let first = starts[..blocks]
                .iter()
                .rposition(|s| s.is_multiple_of(size))
                .unwrap_or(0);
            let base = starts[first] / size;
            let run = self.sections(&stream.blocks[first..blocks], false)?;
            let sections = RecordSections::new(run, size as usize);
            while end > base {
                let from = end.saturating_sub(AT_ONCE).max(base);
                let mut offsets = Vec::new();
                sections.for_each(from - base, end - base, |record| {
                    offsets.extend(texts.iter().map(|(channel, _)| text_offset(channel, record, group)));
                    Ok(())
                })?;
                let has_text = |offsets: &[Option<u64>]| {
                    let mut pairs = offsets.iter().zip(texts);
                    pairs.all(|(offset, (_, signal))| offset.is_none_or(|o| signal.has_entry(o)))
                };
                if let Some(last) = offsets.chunks_exact(texts.len()).rposition(has_text) {
                    return Ok(from + last as u64 + 1);
                }
                end = from;
            }
            blocks = first;
        }
        Ok(0)
    }

    /// Cut stream `i` to its first `length` bytes. Compressed data is written
    /// anew only to take away whole `records`: readers ignore a part of one.
    fn shorten(&mut self, i: usize, length: u64, records: bool) -> Result<(), MdfError> {
        let mut excess = total_len(&self.streams[i].blocks).saturating_sub(length);
        loop {
            let stream = &mut self.streams[i];
            let Some(block) = stream.blocks.last_mut().filter(|_| excess > 0) else {
                return Ok(());
            };
            if excess >= block.len {
                excess -= block.len;
                stream.blocks.pop();
                continue;
            }
            if block.zip.is_some() {
                if !records {
                    return Ok(());
                }
                let zipped = DzBlock::from_bytes(bytes_from(self.data, block.addr, 24)?)?;
                let mut bytes = zipped.decompress()?;
                bytes.truncate((block.len - excess) as usize);
                let columns = (zipped.zip_type == ZIP_TYPE_TRANSPOSE_DEFLATE).then_some(zipped.zip_parameter);
                let shorter = dz_block::encode(zipped.org_block_type, &bytes, columns);
                self.rewritten.insert(block.addr, shorter);
                self.without_text = self.without_text.saturating_add(excess);
            }
            block.len -= excess;
            return Ok(());
        }
    }

    /// `blocks` as the readers' record and signal streams take them.
    fn sections(&self, blocks: &[Block], signal: bool) -> Result<Vec<Section<'a>>, MdfError> {
        let ids: &[&str] = if signal { &["##SD"] } else { &["##DT", "##DV"] };
        let section = |block: &Block| match block.zip {
            Some(_) => Section::at(self.data, block.addr, ids),
            None => Ok(Section::Plain(DataBlock {
                header: BlockHeader::from_bytes(slice_at(self.data, block.addr, 24)?)?,
                data: slice_at(self.data, block.addr + 24, block.len)?,
            })),
        };
        blocks.iter().map(section).collect()
    }

    /// How much of the input is kept, and how many bytes in it or behind it
    /// belong to nothing that is.
    fn kept_bytes(&self, found: &Found) -> (u64, u64) {
        let end = |addr| self.header(addr).map_or(addr, |h| addr + h.block_len.max(24));
        let mut used = vec![(0, FIRST_BLOCK, false)];
        used.extend(self.metadata.iter().map(|(&addr, &end)| (addr, end, false)));
        used.extend(found.other.iter().map(|&(addr, end)| (addr, end, false)));
        for stream in &self.streams {
            used.extend(stream.lists.iter().map(|&addr| (addr, end(addr), false)));
            used.extend(stream.blocks.iter().map(|b| match b.zip {
                Some(_) => (b.addr, end(b.addr), true),
                None => (b.addr, b.addr + 24 + b.len, true),
            }));
        }
        // An empty block is no loss.
        let empty = found.data.iter().filter(|&&addr| end(addr) == addr + 24);
        used.extend(empty.map(|&addr| (addr, addr + 24, true)));
        used.sort_unstable();

        // Other programs may leave gaps, except behind the data that was open.
        let Policy { finished, own, flags } = self.policy;
        let counts = |behind_data| own || (behind_data && (finished || flags & (LAST_DT_LENGTH | LAST_DL) != 0));
        let (mut kept, mut dropped, mut behind_data) = (0, 0, false);
        for (start, end, is_data) in used {
            // Up to 7 bytes are padding.
            if start >= kept + 8 && counts(behind_data) {
                dropped += start - kept;
            }
            if end > kept {
                (kept, behind_data) = (end, is_data);
            }
        }
        if !counts(behind_data) {
            return (self.size(), dropped);
        }
        (kept, dropped + (self.size() - kept))
    }

    /// Write what changes for `group`, which has `records` records.
    fn write_group(&mut self, group: &Group, records: u64, changes: &mut Changes) -> Result<(), MdfError> {
        // The groups of an unsorted data group share their stream.
        if self.written.insert(group.stream) {
            self.write_stream(group.stream, changes)?;
        }
        for text in &group.texts {
            if !text.lost {
                if let Values::Stream(stream) = text.values {
                    self.write_stream(stream, changes)?;
                }
                continue;
            }
            // A channel of fixed length, all of whose values are invalid: the
            // field in the records stays. asammdf fails to read the whole group
            // if a channel of variable length has no signal data.
            let fields = text.addr + 24 + text.block.header.links_nr * 8;
            let flags = text.block.flags | CN_FLAG_ALL_INVALID;
            changes.patch(text.addr + CN_DATA_LINK, 0);
            changes.patches.push((fields, vec![0]));
            changes.patches.push((fields + 12, flags.to_le_bytes().to_vec()));
        }
        if self.streams[group.stream].record_size > 0 && records != group.block.cycles_nr {
            changes.patch(group.cg_addr + 24 + group.block.header.links_nr * 8 + 8, records);
        }
        Ok(())
    }

    /// Write the lengths and the list of stream `i`, if they have to change.
    fn write_stream(&mut self, i: usize, changes: &mut Changes) -> Result<(), MdfError> {
        let stream = &self.streams[i];
        let mut changed = stream.nil || stream.cut;
        for block in stream.blocks.iter().filter(|b| b.zip.is_none()) {
            if self.header(block.addr).is_none_or(|h| h.block_len != 24 + block.len) {
                changes.patch(block.addr + 8, 24 + block.len);
                changes.resized.insert(block.addr);
                changed = true;
            }
        }
        // While a file is written its lists have one block each.
        let is_list = |&&addr: &&u64| self.header(addr).is_some_and(|h| h.id == "##DL");
        let lists = stream.lists.iter().filter(is_list).count();
        let Policy { finished, own, flags } = self.policy;
        changed |= !finished && (own && lists > 1 || flags & LAST_DL != 0 && lists > 0);

        let used = |blocks: &[Block]| -> Vec<Block> { blocks.iter().filter(|b| b.len > 0).cloned().collect() };
        let mut blocks = used(&stream.blocks);
        changed |= !(blocks.iter().map(|b| b.addr)).eq(used(&stream.listed).iter().map(|b| b.addr));
        for block in &mut blocks {
            if let Some(shorter) = self.rewritten.remove(&block.addr) {
                let old = std::mem::replace(&mut block.addr, changes.append(&shorter));
                changes.shortened.insert(block.addr, old);
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        let target = match &blocks[..] {
            [] => 0,
            [only] => only.addr,
            _ => append_list(&blocks, stream.signal, changes)?,
        };
        if target != stream.target {
            changes.patch(stream.link, target);
        }
        Ok(())
    }
}

/// Append one list of all `blocks`, as the writer does for a finished group,
/// and return its address.
pub(crate) fn append_list(blocks: &[Block], signal: bool, changes: &mut Changes) -> Result<u64, MdfError> {
    let addrs = blocks.iter().map(|b| b.addr).collect();
    let (last, others) = blocks.split_last().expect("several blocks");
    // Only the last block of an equal-length list may differ.
    let length = blocks[0].len;
    let equal = !signal && others.iter().all(|b| b.len == length) && last.len <= length;
    let list = if equal {
        DataListBlock::new_equal(addrs, length)
    } else {
        let mut end = 0;
        let offsets = blocks.iter().map(|b| {
            end += b.len;
            end - b.len
        });
        DataListBlock::new_variable(addrs, offsets.collect())
    };
    let first_dl = changes.append(&list.to_bytes()?);
    let Some(zip_type) = blocks.iter().find_map(|b| b.zip) else {
        return Ok(first_dl);
    };
    let header = HeaderListBlock {
        header: BlockHeader::default(),
        first_dl,
        flags: equal.into(),
        zip_type,
    };
    Ok(changes.append(&header.to_bytes()?))
}

fn is_data(id: &[u8; 4]) -> bool {
    matches!(id, b"##DT" | b"##DV" | b"##SD" | b"##DZ")
}

fn open_end(records: &[u8], at_end: bool) -> OpenEnd {
    OpenEnd {
        room: records.len() as u64,
        written: written_bytes(records),
        at_end,
    }
}

/// Whether the compressed `block` holds what its header says.
fn inflates(data: &[u8], block: &Block) -> bool {
    let bytes = bytes_from(data, block.addr, 24);
    bytes.and_then(|b| DzBlock::from_bytes(b)?.decompress()).is_ok()
}

/// Whether the values that `record` refers to are there.
fn has_texts(record: &[u8], group: &Group, texts: &[(&ChannelBlock, Signal)]) -> bool {
    let mut texts = texts.iter();
    texts.all(|(channel, signal)| text_offset(channel, record, group).is_none_or(|o| signal.has_entry(o)))
}

/// The values of a text channel.
enum Signal<'a> {
    Stream(VlsdStream<'a>),
    /// Whole entries of this many bytes together.
    Entries(u64),
}

impl Signal<'_> {
    fn has_entry(&self, offset: u64) -> bool {
        match self {
            Signal::Stream(stream) => stream.has_entry(offset),
            Signal::Entries(bytes) => offset < *bytes,
        }
    }
}

/// Where `record` says its value of the text channel `channel` starts; `None`
/// for a value that is invalid.
fn text_offset(channel: &ChannelBlock, record: &[u8], group: &Group) -> Option<u64> {
    let id_len = usize::from(group.id_len);
    if !check_value_validity(record, id_len, group.block.samples_byte_nr, channel) {
        return None;
    }
    vlsd_offset(channel, record, id_len).ok()
}
