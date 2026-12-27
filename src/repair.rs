//! Finishing the file of a recording that crashed or was never finalized.
//!
//! The plan is made first, from the mapped input: which data blocks belong to
//! which group or text channel ([`Stream`]), how long each one really is, and
//! which bytes of the file have to change. Only then the output is written: a
//! copy of the input, new block lists at its end, the changed links, lengths
//! and counts, and the `MDF     ` mark as the very last step.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Bound;

use crate::blocks::channel_block::{CN_DATA_LINK, ChannelBlock};
use crate::blocks::channel_group_block::{CG_FLAG_REMOTE_MASTER, ChannelGroupBlock};
use crate::blocks::common::{BlockHeader, BlockParse, bytes_from, read_string_block, slice_at};
use crate::blocks::data_block::DataBlock;
use crate::blocks::data_group_block::DataGroupBlock;
use crate::blocks::data_list_block::DataListBlock;
use crate::blocks::dz_block::{self, DzBlock, DzInfo, HeaderListBlock, ZIP_TYPE_TRANSPOSE_DEFLATE};
use crate::blocks::header_block::HeaderBlock;
use crate::blocks::identification_block::IdentificationBlock;
use crate::blocks::limits::WalkLimits;
use crate::blocks::list_data_block::ListDataBlock;
use crate::error::MdfError;
use crate::output_file::replace_file;
use crate::parsing::decoder::{CN_FLAG_ALL_INVALID, check_value_validity, vlsd_offset};
use crate::parsing::record_stream::{RecordSections, Section, VlsdStream};
use crate::types::RepairReport;

/// `id_unfin_flags` that can be repaired: the cycle counters (bit 0), the
/// length of the last `##DT` block (bit 2) and the last `##DL` (bit 4) are
/// not up to date.
const CYCLE_COUNTERS: u16 = 1;
const LAST_DT_LENGTH: u16 = 1 << 2;
const LAST_DL: u16 = 1 << 4;

/// `cg_flags` bit 0: the group stores the values of a variable-length channel.
const CG_FLAG_VLSD: u16 = 1;

/// Offset of a `##DG` block's links to the next one and to its data.
const DG_NEXT_LINK: u64 = 24;
const DG_DATA_LINK: u64 = 40;

/// The blocks that can lie between or behind data blocks.
const BLOCK_IDS: [&[u8; 4]; 15] = [
    b"##DT", b"##DV", b"##SD", b"##DZ", b"##DL", b"##HL", b"##DG", b"##CG", b"##CN", b"##TX", b"##MD", b"##CC",
    b"##SI", b"##AT", b"##FH",
];

/// Where the first block may be: behind the identification.
const FIRST_BLOCK: u64 = 64;

/// Finish the file of a recording that crashed or was never finalized.
///
/// Lists every whole record that is in the file, also those written after the
/// last flush, corrects block lengths and record counts, and marks the file as
/// finished. A finished, intact file is copied unchanged.
///
/// What is not recovered:
///
/// * an incomplete record or block at the end, and zeros there (they come from
///   preallocated files and power cuts);
/// * the last records of a group when the text they refer to is not in the file.
///   When none of a channel's text is, the channel is marked as invalid
///   instead, and the other channels keep all records;
/// * data blocks that no list names, when several groups could own them.
///
/// Files of other programs are repaired if they are sorted and only their
/// record counts, the length of the last data block or the end of the block
/// list are missing.
///
/// The output is written to a temporary file in its directory and renamed when
/// it is complete, so `output_path` may be the input itself, and a failed
/// repair leaves an existing output file as it was. No program may still be
/// writing to the input.
///
/// # Arguments
/// * `input_path` - Path to the damaged MF4 file
/// * `output_path` - Destination path for the repaired file
///
/// # Errors
/// [`MdfError::Unsupported`] for a file that is unfinished in another way or
/// unsorted, and other errors for one whose metadata is damaged or cut off.
pub fn repair_file(input_path: &str, output_path: &str) -> Result<RepairReport, MdfError> {
    replace_file(output_path.as_ref(), &[input_path.as_ref()], |output| {
        repair_to_file(input_path, output)
    })
}

fn repair_to_file(input_path: &str, mut output: File) -> Result<RepairReport, MdfError> {
    let failed = |e| MdfError::at_path(e, "open", input_path);
    let mut input = File::open(input_path).map_err(failed)?;
    let (plan, size) = {
        let mapped = crate::mapping::map(&input).map_err(failed)?;
        let plan = plan(&mapped).map_err(|e| e.in_file(input_path))?;
        (plan, mapped.len() as u64)
    };
    let Outcome { report, changes } = plan;
    let copied = changes.as_ref().map_or(size, |c| c.kept);
    input.seek(SeekFrom::Start(0))?;
    if std::io::copy(&mut input.take(copied), &mut output)? != copied {
        return Err(MdfError::InvalidFile(format!(
            "'{input_path}' became shorter during the repair"
        )));
    }
    if let Some(changes) = changes {
        output.write_all(&changes.appended)?;
        for (position, bytes) in &changes.patches {
            output.seek(SeekFrom::Start(*position))?;
            output.write_all(bytes)?;
        }
        // id_unfin_flags and id_custom_unfin_flags, and then the mark.
        output.seek(SeekFrom::Start(60))?;
        output.write_all(&[0; 4])?;
        output.seek(SeekFrom::Start(0))?;
        output.write_all(b"MDF     ")?;
    }
    output.flush()?;
    Ok(report)
}

/// What to report, and what to change (`None`: nothing).
struct Outcome {
    report: RepairReport,
    changes: Option<Changes>,
}

struct Changes {
    /// Bytes of the input that are kept.
    kept: u64,
    /// New blocks, written behind them, with their padding.
    appended: Vec<u8>,
    /// Bytes to overwrite, by position.
    patches: Vec<(u64, Vec<u8>)>,
}

impl Changes {
    /// Add `block` at the next multiple of 8 and return its address.
    fn append(&mut self, block: &[u8]) -> u64 {
        let end = self.kept + self.appended.len() as u64;
        let at = end.next_multiple_of(8);
        self.appended.resize((at - self.kept) as usize, 0);
        self.appended.extend_from_slice(block);
        at
    }

    fn patch(&mut self, position: u64, value: u64) {
        self.patches.push((position, value.to_le_bytes().to_vec()));
    }
}

/// One data block of a [`Stream`].
#[derive(Clone, Debug, PartialEq)]
struct Block {
    addr: u64,
    /// Bytes of its (uncompressed) data section that are used.
    len: u64,
    /// `dz_zip_type` of a `##DZ` block.
    zip: Option<u8>,
    /// The file ends before the block does.
    cut: bool,
}

/// The data blocks of a channel group or a text channel, in order.
struct Stream {
    /// Position of the link to them.
    link: u64,
    target: u64,
    /// Whether it is signal data (`##SD`).
    signal: bool,
    /// Bytes per record; 0 for signal data.
    record_size: u64,
    blocks: Vec<Block>,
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
    /// A block that may belong here could not be assigned. Adding a later one
    /// would leave a hole.
    blocked: bool,
}

/// Bytes in the data sections of `blocks`.
fn total_len(blocks: &[Block]) -> u64 {
    blocks.iter().fold(0, |n, b| n.saturating_add(b.len))
}

impl Stream {
    fn len(&self) -> u64 {
        total_len(&self.blocks)
    }
}

/// A text or byte channel of variable length.
struct TextChannel {
    addr: u64,
    block: ChannelBlock,
    stream: usize,
    /// Its values were never written.
    lost: bool,
}

struct Group {
    cg_addr: u64,
    block: ChannelGroupBlock,
    id_len: u8,
    stream: usize,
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
    /// The header of a `##DZ` block.
    info: Option<DzInfo>,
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
}

impl Found {
    /// The first block behind `position`.
    fn next(&self, position: u64) -> Option<u64> {
        let behind = (Bound::Excluded(position), Bound::Unbounded);
        self.starts.range(behind).next().copied()
    }
}

struct Repair<'a> {
    data: &'a [u8],
    policy: Policy,
    streams: Vec<Stream>,
    groups: Vec<Group>,
    /// Address of each data group, and the number of groups and streams in
    /// front of it.
    data_groups: Vec<(u64, usize, usize)>,
    /// Record count of groups that are left alone.
    other_records: u64,
    unsupported: Option<&'static str>,
    /// Data of a group that is not supported is cut off.
    damaged: bool,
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
}

fn plan(data: &[u8]) -> Result<Outcome, MdfError> {
    let (id, finished) = IdentificationBlock::from_unfinalized_bytes(data)?;
    let policy = Policy {
        finished,
        own: id.program_identifier.starts_with("mf4-rs"),
        flags: id.standard_unfinalized_flags,
    };
    if !finished {
        check_flags(id.standard_unfinalized_flags, id.custom_unfinalized_flags)?;
    }
    let mut repair = Repair {
        data,
        policy,
        streams: Vec::new(),
        groups: Vec::new(),
        data_groups: Vec::new(),
        other_records: 0,
        unsupported: None,
        damaged: false,
        links: data.len() as u64 / 8,
        metadata: HashMap::new(),
        named: HashSet::new(),
        rewritten: HashMap::new(),
        without_text: 0,
        patches: Vec::new(),
    };
    let complete = repair.read_groups()?;
    let needed = repair.mark_open_groups() || !complete;
    if !needed && finished {
        return Ok(repair.unchanged());
    }
    if let Some(reason) = repair.unsupported {
        return Err(MdfError::Unsupported(format!("cannot repair {reason}")));
    }
    repair.run()
}

/// Refuse a file that is unfinished in a way that is not handled.
fn check_flags(standard: u16, custom: u16) -> Result<(), MdfError> {
    let reason = match standard & !(CYCLE_COUNTERS | LAST_DT_LENGTH | LAST_DL) {
        0 if custom == 0 => return Ok(()),
        0 => "in a way only the program that wrote it knows (custom flags)",
        other => match other.trailing_zeros() {
            1 => "in the record counts of its sample reductions",
            3 | 5 if standard & (1 << 3) != 0 => "in its sample reduction data (last ##RD block)",
            5 => "in the size of variable-length groups (##CG)",
            6 => "in the offsets of its variable-length values",
            _ => "in a way this version does not know",
        },
    };
    Err(MdfError::Unsupported(format!(
        "cannot repair a file that is unfinished {reason}: flags {standard:#x}, custom flags {custom:#x}"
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
        if count != 1 {
            if count > 1 && dg.data_block_addr != 0 {
                self.unsupported = Some("an unsorted file (several channel groups share one data group)");
                let stream = self.add_stream(addr + DG_DATA_LINK, dg.data_block_addr, Some(0))?;
                self.damaged |= self.streams.drain(stream..).any(|s| s.cut);
            }
            let stored = channel_groups.iter().filter(|(_, cg)| cg.flags & CG_FLAG_VLSD == 0);
            self.other_records = stored.fold(self.other_records, |n, (_, cg)| n.saturating_add(cg.cycles_nr));
            return Ok(Some(dg.next_dg_addr));
        }
        let (cg_addr, cg) = channel_groups.remove(0);
        if cg.flags & CG_FLAG_REMOTE_MASTER != 0 {
            self.unsupported = Some("a column-oriented file (its groups share a master channel)");
        }

        let mut texts = Vec::new();
        let list = limits.start_list();
        let mut next = cg.first_ch_addr;
        while next != 0 {
            limits.visit(list, next, "channel")?;
            let Some(bytes) = self.whole(next) else {
                return Ok(None);
            };
            let block = ChannelBlock::from_bytes(bytes)?;
            limits.channel(&block)?;
            let addr = std::mem::replace(&mut next, block.next_ch_addr);
            if block.channel_type == 1 {
                texts.push((addr, block));
            }
        }

        let record_size =
            u64::from(dg.record_id_len) + u64::from(cg.samples_byte_nr) + u64::from(cg.invalidation_bytes_nr);
        let stream = self.add_stream(addr + DG_DATA_LINK, dg.data_block_addr, Some(record_size))?;
        let mut channels = Vec::with_capacity(texts.len());
        for (addr, block) in texts {
            let stream = self.add_stream(addr + CN_DATA_LINK, block.data, None)?;
            channels.push(TextChannel {
                addr,
                block,
                stream,
                lost: false,
            });
        }
        self.groups.push(Group {
            cg_addr,
            block: cg,
            id_len: dg.record_id_len,
            stream,
            texts: channels,
            open: false,
        });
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
            blocks: Vec::new(),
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
            let texts_cut = group.texts.iter().any(|t| cut(&self.streams[t.stream]));
            group.open = !finished || unlisted || data.cut || texts_cut;
            let takes = |s: &Stream| match finished {
                true => own && (s.cut || (s.signal && s.target == 0) || (!s.signal && unlisted)),
                false => own || (flags & LAST_DL != 0 && !s.lists.is_empty()),
            };
            for s in std::iter::once(group.stream).chain(group.texts.iter().map(|t| t.stream)) {
                self.streams[s].takes = group.open && takes(&self.streams[s]);
            }
        }
        self.damaged || self.groups.iter().any(|g| g.open)
    }

    /// Whole records the input lists for `group`, if it stores any bytes.
    fn listed_records(&self, group: &Group) -> Option<u64> {
        let data = &self.streams[group.stream];
        total_len(&data.listed).checked_div(data.record_size)
    }

    fn unchanged(&self) -> Outcome {
        let records = |g| self.listed_records(g).unwrap_or(g.block.cycles_nr);
        let report = RepairReport {
            records: (self.groups.iter()).fold(self.other_records, |n, g| n.saturating_add(records(g))),
            ..Default::default()
        };
        Outcome { report, changes: None }
    }

    fn run(mut self) -> Result<Outcome, MdfError> {
        self.read_metadata()?;
        // A text channel that never got a data block has a link to nowhere.
        for group in &mut self.groups {
            group.open |= group.texts.iter().any(|t| self.streams[t.stream].cut);
        }
        let mut owners = HashMap::new();
        for (i, stream) in self.streams.iter().enumerate() {
            for block in &stream.blocks {
                if owners.insert(block.addr, i).is_some() {
                    return Err(MdfError::InvalidFile(format!(
                        "the data block at {:#x} is listed twice",
                        block.addr
                    )));
                }
            }
        }
        let found = self.find_blocks();
        for i in 0..self.streams.len() {
            if self.streams[i].takes
                && let Some(last) = self.streams[i].blocks.last()
                && let Some(len) = self.settled_len(&self.streams[i], last, &found)
                && let Some(last) = self.streams[i].blocks.last_mut()
            {
                last.len = len;
            }
        }
        self.assign_listed(&found, &mut owners);
        self.assign_others(&found, &mut owners);
        self.adjust_ends(&found)?;

        let mut report = RepairReport {
            records: self.other_records,
            ..Default::default()
        };
        let mut counts = Vec::with_capacity(self.groups.len());
        for g in 0..self.groups.len() {
            let Group { stream, open, .. } = self.groups[g];
            let records = match self.streams[stream].record_size {
                0 => self.groups[g].block.cycles_nr,
                size if !open => self.streams[stream].len() / size,
                _ => self.finish_records(g, &mut report.lost_channels)?,
            };
            report.records = report.records.saturating_add(records);
            if let (true, Some(listed)) = (open, self.listed_records(&self.groups[g])) {
                report.recovered_records += records.saturating_sub(listed);
            }
            counts.push(records);
        }

        let (kept, dropped) = self.kept_bytes(&found);
        report.dropped_bytes = dropped.saturating_add(self.without_text);
        let mut changes = Changes {
            kept,
            appended: Vec::new(),
            patches: Vec::new(),
        };
        for (group, records) in std::mem::take(&mut self.groups).iter().zip(counts) {
            if group.open {
                self.write_group(group, records, &mut changes)?;
            }
        }
        for &(position, value) in &self.patches {
            changes.patch(position, value);
        }
        if self.policy.finished && changes.patches.is_empty() {
            // E.g. a finished file with an empty group.
            report.dropped_bytes = 0;
            return Ok(Outcome { report, changes: None });
        }
        Ok(Outcome {
            report,
            changes: Some(changes),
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
    fn find_blocks(&self) -> Found {
        let mut found = Found::default();
        found.starts.extend(self.metadata.keys());
        for stream in &self.streams {
            found.starts.extend(stream.blocks.iter().map(|b| b.addr));
            found.starts.extend(&stream.lists);
        }
        let last_listed = self.streams.iter().flat_map(|s| &s.blocks).map(|b| b.addr).max();
        let mut position = match (self.policy.own, last_listed) {
            (true, _) => FIRST_BLOCK,
            (false, Some(last)) if self.streams.iter().any(|s| s.takes) => last,
            _ => return found,
        };
        while position < self.size() {
            if self.is_start_of_header(position) {
                found.starts.insert(position);
                break;
            }
            let Some((id, end)) = self.block_here(position) else {
                // The data of a block whose length was not written yet.
                let next = found.next(position).unwrap_or(self.size());
                position = self.find_header(position + 8, next).unwrap_or(next);
                continue;
            };
            found.starts.insert(position);
            match &id[2..] {
                b"DT" | b"DV" | b"SD" | b"DZ" => found.data.push(position),
                b"DL" => found.lists.push(position),
                _ => {}
            }
            if !matches!(&id[2..], b"DT" | b"DV" | b"SD" | b"DZ") && end <= self.size() {
                found.other.push((position, end));
            }
            position = end.next_multiple_of(8);
        }
        found
    }

    /// Id and end of the block at `position`, if there is one.
    fn block_here(&self, position: u64) -> Option<([u8; 4], u64)> {
        let bytes = slice_at(self.data, position, 24).ok()?;
        let header = BlockHeader::from_bytes(bytes).ok()?;
        let id: [u8; 4] = bytes[..4].try_into().expect("4 bytes");
        let named = id.starts_with(b"##") && id[2..].iter().all(u8::is_ascii_uppercase);
        let open = self.policy.flags & LAST_DT_LENGTH != 0 && &id == b"##DT";
        let length = if open {
            header.block_len.max(24)
        } else {
            header.block_len
        };
        let links = header.links_nr.checked_mul(8)?.checked_add(24)?;
        // An end that cannot be rounded up is none.
        let end = position.checked_add(length).filter(|&end| end < u64::MAX - 8)?;
        (named && links <= length).then_some((id, end))
    }

    /// The first block header in `[from, to)`, where only records should be:
    /// this crate's writer corrects the length of a block that is listed later
    /// than it starts the next one. All fields must fit the kind of block.
    fn find_header(&self, from: u64, to: u64) -> Option<u64> {
        if !self.policy.own {
            return None;
        }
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
                "##DT" | "##DV" | "##SD" | "##DZ" => links_nr == 0 && block_len >= 24,
                "##DL" => links_nr > 1 && (16..=8 + 8 * links_nr).contains(&data),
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
    fn candidate(&self, addr: u64) -> Option<Candidate> {
        let header = self.header(addr)?;
        if header.id != "##DZ" {
            let signal = header.id == "##SD";
            let block = self.data_block(addr, signal).ok()??;
            return Some(Candidate {
                block,
                signal,
                info: None,
            });
        }
        let info = DzInfo::from_bytes(self.whole(addr)?).ok()?;
        let signal = info.org_block_id() == "##SD";
        let block = self.data_block(addr, signal).ok()??;
        // The header of a block may be on the disk, and its data not.
        inflates(self.data, &block).then_some(Candidate {
            block,
            signal,
            info: Some(info),
        })
    }

    /// The length of `block` as part of `stream`, or `None` if it cannot be.
    ///
    /// The writer of this crate puts the right length into a block when the
    /// group starts the next one, or later if the block was listed before. So
    /// all bytes up to the following block are records, but for the padding.
    fn settled_len(&self, stream: &Stream, block: &Block, found: &Found) -> Option<u64> {
        let size = stream.record_size;
        if stream.signal || block.cut || !self.policy.own {
            return Some(block.len);
        }
        if size == 0 {
            return None;
        }
        let whole = block.len.is_multiple_of(size).then_some(block.len);
        let (None, Some(next)) = (block.zip, found.next(block.addr)) else {
            return whole;
        };
        let room = slice_at(self.data, block.addr + 24, next - block.addr - 24).ok()?;
        let is_padding = |bytes: &[u8]| bytes.len() < 8 && written_bytes(bytes) == 0;
        if is_padding(room.get(block.len as usize..)?) {
            return whole;
        }
        let mut len = room.len() - room.len() % size as usize;
        if !is_padding(&room[len..]) {
            return None;
        }
        // Small records of zeros cannot be told from the padding.
        while len > block.len as usize && is_padding(&room[len - size as usize..]) {
            len -= size as usize;
        }
        Some(len as u64)
    }

    /// The length `block` has as the next one of stream `i`, if it can be that.
    fn fits(&self, i: usize, candidate: &Candidate, found: &Found) -> Option<u64> {
        let Candidate { block, signal, .. } = candidate;
        let stream = &self.streams[i];
        let last = stream.blocks.last().map_or(stream.link, |b| b.addr);
        if !stream.takes || stream.signal != *signal || block.addr <= last {
            return None;
        }
        self.settled_len(stream, block, found)
    }

    /// Assign the blocks named by lists that are in the file, but were not
    /// linked any more. A list belongs to the stream that has its other blocks,
    /// or whose length is the offset it gives for the first new one.
    fn assign_listed(&mut self, found: &Found, owners: &mut HashMap<u64, usize>) {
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
            let known = named.iter().find_map(|(link, _)| owners.get(link)).copied();
            let owner = known.or_else(|| continued.get(&addr).copied()).or_else(|| {
                let &(link, offset) = (named.first()).filter(|(l, _)| data.contains(l) && !self.named.contains(l))?;
                let candidate = self.candidate(link)?;
                self.only_owner(&candidate, found, Some(offset)).map(|(owner, _)| owner)
            });
            for (link, offset) in named {
                self.named.insert(link);
                let Some(owner) = owner else { continue };
                if owners.get(&link) == Some(&owner) {
                    continue;
                }
                let free = data.contains(&link) && !refused.contains(&link) && !owners.contains_key(&link);
                let stream = &self.streams[owner];
                let next = if free && !stream.blocked && offset == stream.len() {
                    self.candidate(link)
                } else {
                    None
                };
                match next.and_then(|next| Some((self.fits(owner, &next, found)?, next.block))) {
                    Some((len, block)) => {
                        self.streams[owner].blocks.push(Block { len, ..block });
                        owners.insert(link, owner);
                    }
                    // The rest would leave a hole.
                    None => self.streams[owner].blocked = true,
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

    /// Assign the remaining blocks where only one stream can own them.
    fn assign_others(&mut self, found: &Found, owners: &mut HashMap<u64, usize>) {
        for &addr in &found.data {
            if owners.contains_key(&addr) || self.named.contains(&addr) {
                continue;
            }
            let Some(candidate) = self.candidate(addr) else {
                // Whose data is missing here is not known.
                self.streams.iter_mut().for_each(|s| s.blocked = true);
                continue;
            };
            let room = found.next(addr).unwrap_or(self.size()) - addr - 24;
            if candidate.block.len == 0 && candidate.block.zip.is_none() && room < 8 {
                continue; // Replaced by a later one.
            }
            if let Some((owner, len)) = self.only_owner(&candidate, found, None) {
                let block = Block { len, ..candidate.block };
                self.streams[owner].blocks.push(block);
                owners.insert(addr, owner);
            }
        }
    }

    /// The one stream that can continue with `candidate` (at stream position
    /// `offset`, where that is known), and the block's length in it. If there
    /// are several, nothing can be added to any of them from here on.
    fn only_owner(&mut self, candidate: &Candidate, found: &Found, offset: Option<u64>) -> Option<(usize, u64)> {
        let mut owners: Vec<(usize, u64)> = (0..self.streams.len())
            .filter(|&i| offset.is_none_or(|offset| offset == self.streams[i].len()))
            .filter_map(|i| Some((i, self.fits(i, candidate, found)?)))
            .collect();
        // Records are transposed by their size.
        let columns = candidate.info.filter(|i| i.zip_type == ZIP_TYPE_TRANSPOSE_DEFLATE);
        if let Some(info) = columns.filter(|_| owners.len() > 1 && !candidate.signal) {
            owners.retain(|&(i, _)| self.streams[i].record_size == u64::from(info.zip_parameter));
        }
        if let [only] = owners[..] {
            return (!self.streams[only.0].blocked).then_some(only);
        }
        owners.into_iter().for_each(|(i, _)| self.streams[i].blocked = true);
        None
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
            let total = stream.len();
            let size = stream.record_size;
            let Some(block) = stream.blocks.last_mut().filter(|b| b.zip.is_none()) else {
                continue;
            };
            let begin = block.addr + 24;
            if stream.signal {
                if block.cut && own {
                    block.len = whole_entries(slice_at(data, begin, block.len)?);
                }
            } else if size > 0 && (own || flags & LAST_DT_LENGTH != 0) {
                let behind = begin + block.len;
                let tail = slice_at(data, behind, limit(block.addr).saturating_sub(behind))?;
                let whole = (total + tail.len() as u64) / size * size;
                let used = (total + written_bytes(tail)).next_multiple_of(size).min(whole);
                block.len += used.saturating_sub(total);
            }
        }
        Ok(())
    }

    /// Decide which records of an open group are kept and cut its blocks to
    /// them. Names text channels without any text in `lost`.
    fn finish_records(&mut self, g: usize, lost: &mut Vec<String>) -> Result<u64, MdfError> {
        let group = &self.groups[g];
        let stream = &self.streams[group.stream];
        let size = stream.record_size;
        let stored = stream.len() / size;
        let mut lost_here = Vec::new();
        let mut checked = Vec::new();
        for (i, text) in group.texts.iter().enumerate() {
            let invalid = text.block.flags & CN_FLAG_ALL_INVALID != 0;
            if self.streams[text.stream].len() > 0 {
                if !invalid {
                    let signal = self.sections(&self.streams[text.stream].blocks, true)?;
                    checked.push((&text.block, VlsdStream::from_sections(signal)));
                }
            } else if stored > 0 && !invalid {
                lost.push(read_string_block(self.data, text.block.name_addr)?.unwrap_or_default());
                lost_here.push(i);
            }
        }
        let records = match checked.is_empty() {
            true => stored,
            false => self.records_with_text(group, stored, &checked)?,
        };
        drop(checked);
        for i in lost_here {
            self.groups[g].texts[i].lost = true;
        }
        let stream = self.groups[g].stream;
        self.shorten(stream, records * size, records < stored)?;
        Ok(records)
    }

    /// The first `records` records of `group` without those at the end whose
    /// text is not in the signal data of one of the channels `texts`.
    fn records_with_text(
        &self,
        group: &Group,
        records: u64,
        texts: &[(&ChannelBlock, VlsdStream)],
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
        loop {
            let stream = &mut self.streams[i];
            let excess = stream.len().saturating_sub(length);
            let Some(block) = stream.blocks.last_mut().filter(|_| excess > 0) else {
                return Ok(());
            };
            if excess >= block.len {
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
        self.write_stream(group.stream, changes)?;
        for text in &group.texts {
            if !text.lost {
                self.write_stream(text.stream, changes)?;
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
                block.addr = changes.append(&shorter);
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
fn append_list(blocks: &[Block], signal: bool, changes: &mut Changes) -> Result<u64, MdfError> {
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

/// Whether the compressed `block` holds what its header says.
fn inflates(data: &[u8], block: &Block) -> bool {
    let bytes = bytes_from(data, block.addr, 24);
    bytes.and_then(|b| DzBlock::from_bytes(b)?.decompress()).is_ok()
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
