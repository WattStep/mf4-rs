//! Sorting an unsorted file: a data group for each channel group, and signal
//! data blocks for the texts that had a channel group of their own.
//!
//! How much each group has is known from the pass that found its records
//! ([`Interleaved`](crate::parsing::interleaved::Interleaved)), so the place of
//! every byte is decided first. A second pass then copies the records there
//! through small buffers. All other blocks stay where they are; the sorted
//! records take the place of the old data blocks, and what does not fit there
//! goes to the end.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};

use crate::block_layout::FileLayout;
use crate::blocks::channel_block::ChannelBlock;
use crate::blocks::common::{BlockHeader, BlockParse, bytes_from};
use crate::blocks::data_group_block::DataGroupBlock;
use crate::blocks::data_list_block::DataListBlock;
use crate::blocks::dz_block::HeaderListBlock;
use crate::blocks::identification_block::{FINALIZED_ID, UNFINALIZED_ID};
use crate::blocks::limits::{ChannelLists, WalkLimits};
use crate::error::MdfError;
use crate::parsing::correction::FileView;
use crate::parsing::interleaved::{Framing, Interleaved, Scan};
use crate::parsing::mdf_file::MdfFile;
use crate::parsing::raw_data_group::RawDataGroup;
use crate::parsing::record_stream::RecordSections;
use crate::parsing::unfinished::{Block, Changes, append_list};
use crate::types::RepairReport;

/// Bytes that may wait to be written, for all groups together.
const BUFFERS: usize = 64 << 20;
/// Most bytes that wait for one group.
const BUFFER: usize = 4 << 20;
/// The records of a group are not split into smaller blocks than this.
const MIN_BLOCK: u64 = 64 << 10;
/// Far behind the end of any file.
const NO_END: u64 = u64::MAX / 2;

/// What is stored together in the output: the records of a channel group,
/// without their ids, or the texts that were in one.
struct Stream {
    signal: bool,
    /// A block ends only at a multiple of this.
    unit: u64,
    /// Records that are kept.
    records: u64,
    bytes: u64,
    /// Where it goes: the blocks with the lengths of their data.
    blocks: Vec<Block>,
    /// Records and bytes so far, the block that is being filled, and how much
    /// of it is.
    seen: u64,
    done: u64,
    block: usize,
    filled: u64,
    buffer: Vec<u8>,
}

/// An unsorted data group.
struct Unsorted<'a> {
    addr: u64,
    group: &'a RawDataGroup,
    places: std::sync::Arc<Interleaved>,
    /// By position of the channel group; `None` for one that is dropped.
    streams: Vec<Option<Stream>>,
    /// Links to the texts: position, and the group they are in.
    links: Vec<(u64, usize)>,
}

/// Free parts of the output, in order. The last one has no end.
struct Space {
    parts: Vec<(u64, u64)>,
    next: usize,
}

impl Space {
    /// Blocks for the data of `stream`.
    fn take(&mut self, stream: &Stream) -> Vec<Block> {
        let mut blocks = Vec::new();
        let mut left = stream.bytes;
        while left > 0 {
            let (start, end) = self.parts[self.next];
            let room = end.saturating_sub(start).saturating_sub(24);
            let len = left.min(room / stream.unit * stream.unit);
            if len < left.min(MIN_BLOCK) {
                self.next += 1;
                continue;
            }
            blocks.push(Block::new(start, len));
            left -= len;
            self.parts[self.next].0 = (start + 24 + len).next_multiple_of(8);
        }
        blocks
    }
}

/// Write the file `mdf`, whose map holds the content of `input`, sorted to
/// `output`. `report` is about `mdf`.
pub(crate) fn write_sorted(
    mdf: &MdfFile,
    input: &[u8],
    output: &mut File,
    report: &mut RepairReport,
) -> Result<(), MdfError> {
    let view = FileView {
        data: &mdf.mmap,
        correction: mdf.correction.as_deref(),
    };
    let mut groups = Vec::new();
    let mut blocks = HashMap::new();
    let mut limits = WalkLimits::new(view.end());
    let mut addr = mdf.header.first_dg_addr;
    for group in &mdf.data_groups {
        if group.is_unsorted() {
            let unsorted = Unsorted::new(addr, group, view, &mut limits)?;
            let known = view.correction.is_some_and(|c| c.places(addr).is_some());
            unsorted.count(report, known, view)?;
            groups.push(unsorted);
            old_blocks(view, group.block.data_block_addr, &mut blocks)?;
        }
        addr = group.block.next_dg_addr;
    }

    // Copy all but the old data blocks, whose place is free now.
    let old = merged(blocks, view.end(), input);
    let mut from = 0;
    for &(start, end) in old.iter().chain([&(view.end(), 0)]) {
        view.copy(from, start, output)?;
        from = end;
    }
    // Not finished before everything is written.
    output.seek(SeekFrom::Start(0))?;
    output.write_all(UNFINALIZED_ID.as_bytes())?;
    let mut parts: Vec<_> = old.iter().map(|&(s, e)| (s.next_multiple_of(8), e)).collect();
    match parts.last_mut().filter(|last| last.1 + 8 > view.end()) {
        Some(last) => last.1 = NO_END,
        None => parts.push((view.end().next_multiple_of(8), NO_END)),
    }

    let mut space = Space { parts, next: 0 };
    for stream in groups.iter_mut().flat_map(Unsorted::streams) {
        stream.blocks = space.take(stream);
    }
    for group in &mut groups {
        group.write_records(view, output)?;
    }

    let end = space.parts.last().map_or(0, |p| p.0);
    let mut changes = Changes {
        kept: end,
        ..Default::default()
    };
    for group in &groups {
        group.write_metadata(&mut changes)?;
    }
    if !changes.appended.is_empty() {
        output.seek(SeekFrom::Start(changes.kept))?;
        output.write_all(&changes.appended)?;
    }
    for (position, bytes) in &changes.patches {
        output.seek(SeekFrom::Start(*position))?;
        output.write_all(bytes)?;
    }
    output.seek(SeekFrom::Start(0))?;
    output.write_all(FINALIZED_ID.as_bytes())?;
    Ok(())
}

impl FileView<'_> {
    /// Write the bytes `[from, to)` to the same place of `output`.
    fn copy(&self, from: u64, to: u64, output: &mut File) -> Result<(), MdfError> {
        let mut at = from;
        while at < to {
            let (bytes, start) = self.part(at);
            let bytes = bytes_from(bytes, start, 1)?;
            let len = (to - at).min(bytes.len() as u64);
            output.seek(SeekFrom::Start(at))?;
            output.write_all(&bytes[..len as usize])?;
            at += len;
        }
        Ok(())
    }
}

/// Collect the data blocks and lists that `target` leads to: address and end.
fn old_blocks(view: FileView<'_>, target: u64, blocks: &mut HashMap<u64, u64>) -> Result<(), MdfError> {
    let mut open = vec![target];
    while let Some(addr) = open.pop() {
        if addr == 0 || blocks.contains_key(&addr) {
            continue;
        }
        let bytes = view.bytes_from(addr, 24)?;
        let header = BlockHeader::from_bytes(bytes)?;
        blocks.insert(addr, addr.saturating_add(header.block_len.max(24)));
        match header.id.as_str() {
            "##HL" => open.push(HeaderListBlock::from_bytes(bytes)?.first_dl),
            "##DL" => {
                let list = DataListBlock::from_bytes(bytes)?;
                open.extend(list.data_links);
                open.push(list.next);
            }
            _ => {}
        }
    }
    Ok(())
}

/// The parts of the file that only `blocks` use, in order.
fn merged(blocks: HashMap<u64, u64>, end: u64, input: &[u8]) -> Vec<(u64, u64)> {
    // In a damaged file, a data block can reach over other blocks.
    let Ok(layout) = FileLayout::from_bytes(input) else {
        return Vec::new();
    };
    let others = layout.blocks.iter().filter(|b| !blocks.contains_key(&b.offset));
    let others: Vec<_> = others.map(|b| (b.offset, b.end_offset)).collect();
    let mut old: Vec<_> = blocks.into_iter().map(|(start, stop)| (start, stop.min(end))).collect();
    old.sort_unstable();
    let mut parts: Vec<(u64, u64)> = Vec::new();
    for (start, stop) in old {
        match parts.last_mut() {
            // Up to 7 bytes between blocks are padding.
            Some(last) if start < last.1 + 8 => last.1 = last.1.max(stop),
            _ => parts.push((start, stop)),
        }
    }
    let mut reach = 0;
    let mut others = others.into_iter().peekable();
    parts.retain(|&(start, stop)| {
        while let Some((_, end)) = others.next_if(|o| o.0 < stop) {
            reach = end.max(reach);
        }
        reach <= start
    });
    parts
}

impl<'a> Unsorted<'a> {
    fn new(addr: u64, group: &'a RawDataGroup, view: FileView<'a>, limits: &mut WalkLimits) -> Result<Self, MdfError> {
        let places = group.places(&group.storage(view.data)?.0)?;
        let mut links = Vec::new();
        let mut streams: Vec<Option<Stream>> = Vec::new();
        for (position, cg) in group.channel_groups.iter().enumerate() {
            let found = places.group(position)?;
            if cg.is_text() {
                if !cg.raw_channels.is_empty() {
                    return Err(MdfError::Unsupported(
                        "cannot sort a file with channels in a group of variable-length values".to_string(),
                    ));
                }
                streams.push(None);
                continue;
            }
            streams.push(Some(Stream::new(false, found.size, found.records, found.bytes)));
            let mut lists = ChannelLists::new(cg.block.first_ch_addr, limits);
            while let Some(addr) = lists.next(limits)? {
                let block = ChannelBlock::from_bytes(bytes_from(view.data, addr, 160)?)?;
                let members = bytes_from(view.data, block.component_addr, 24);
                lists.found(&block, members.is_ok_and(|b| b.starts_with(b"##CN")), limits)?;
                if block.channel_type == 1
                    && let Some(texts) = group.text_group(block.data)
                {
                    links.push((addr + 64, texts));
                }
            }
        }
        for &(_, texts) in &links {
            let found = places.group(texts)?;
            streams[texts].get_or_insert_with(|| Stream::new(true, 1, found.records, found.bytes));
        }
        Ok(Unsorted {
            addr,
            group,
            places,
            streams,
            links,
        })
    }

    fn streams(&mut self) -> impl Iterator<Item = &mut Stream> {
        self.streams.iter_mut().flatten()
    }

    /// Correct what `report` says about this group. Its records are `known`
    /// if the report is based on them, and not on the counts in the file.
    fn count(&self, report: &mut RepairReport, known: bool, view: FileView<'_>) -> Result<(), MdfError> {
        for (position, stream) in self.streams.iter().enumerate() {
            let cg = &self.group.channel_groups[position];
            match stream {
                Some(stream) if !stream.signal && !known => {
                    report.records = (report.records.saturating_sub(cg.block.cycles_nr)).saturating_add(stream.records);
                }
                Some(_) => {}
                None => report.dropped_bytes += self.places.group(position)?.bytes,
            }
        }
        if !known {
            let total = RecordSections::new(self.group.storage(view.data)?.0, 1).bytes();
            report.dropped_bytes += total - self.places.end();
        }
        Ok(())
    }

    /// The second pass over the data.
    fn write_records(&mut self, view: FileView<'_>, output: &mut File) -> Result<(), MdfError> {
        for stream in self.streams.iter().flatten() {
            for block in &stream.blocks {
                let id = if stream.signal { b"##SD" } else { b"##DT" };
                let mut header = [0; 24];
                header[..4].copy_from_slice(id);
                header[8..16].copy_from_slice(&(24 + block.len).to_le_bytes());
                output.seek(SeekFrom::Start(block.addr))?;
                output.write_all(&header)?;
            }
        }
        let sections = RecordSections::new(self.group.storage(view.data)?.0, 1);
        let end = self.places.end();
        let framing = Framing::new(self.places.id_len(), self.places.framed())?;
        let id_len = usize::from(self.places.id_len());
        let mut scan = Scan::new(&framing, 0, end);
        let buffer = BUFFER.min(BUFFERS / self.streams.len());
        let streams = &mut self.streams;
        sections.for_each_span(1, 0, end, |section| {
            scan.feed(section, |record| {
                let Some(stream) = &mut streams[record.group] else {
                    return Ok(());
                };
                stream.seen += 1;
                if stream.seen > stream.records {
                    return Ok(()); // Left out, as its text is missing.
                }
                let bytes = &record.bytes[id_len..];
                if stream.buffer.len() + bytes.len() > buffer {
                    stream.flush(output)?;
                }
                if bytes.len() > buffer {
                    return stream.write(bytes, output);
                }
                stream.buffer.extend_from_slice(bytes);
                Ok(())
            })
        })?;
        for stream in self.streams.iter_mut().flatten() {
            stream.flush(output)?;
            stream.buffer = Vec::new();
            if stream.done != stream.bytes {
                return Err(MdfError::InvalidFile(
                    "the file changed while it was sorted".to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Give each channel group a data group, and the text channels their data.
    fn write_metadata(&self, changes: &mut Changes) -> Result<(), MdfError> {
        let mut targets = Vec::with_capacity(self.streams.len());
        for stream in &self.streams {
            targets.push(match stream {
                Some(stream) => stream.target(changes)?,
                None => 0,
            });
        }
        let mut groups = Vec::new();
        for (position, stream) in self.streams.iter().enumerate() {
            let Some(stream) = stream.as_ref().filter(|s| !s.signal) else {
                continue;
            };
            let cg = &self.group.channel_groups[position];
            let fields = cg.addr + 24 + cg.block.header.links_nr * 8;
            changes.patch(cg.addr + 24, 0); // The next channel group.
            changes.patch(fields, 0); // The record id.
            changes.patch(fields + 8, stream.records);
            groups.push((cg.addr, targets[position]));
        }
        for &(link, texts) in &self.links {
            if targets[texts] == 0 {
                // asammdf cannot read a group with a text channel without data.
                targets[texts] = changes.append(&empty_signal_data());
            }
            changes.patch(link, targets[texts]);
        }
        let old = &self.group.block;
        let mut next = old.next_dg_addr;
        let mut groups = groups.into_iter();
        let first = groups.next().unwrap_or((0, 0));
        for (cg, data) in groups.rev() {
            let block = DataGroupBlock {
                header: BlockHeader {
                    id: "##DG".to_string(),
                    reserved0: 0,
                    block_len: 64,
                    links_nr: 4,
                },
                next_dg_addr: next,
                first_cg_addr: cg,
                data_block_addr: data,
                comment_addr: old.comment_addr,
                record_id_len: 0,
                reserved1: String::new(),
            };
            next = changes.append(&block.to_bytes()?);
        }
        for (i, link) in [next, first.0, first.1].into_iter().enumerate() {
            changes.patch(self.addr + 24 + 8 * i as u64, link);
        }
        // The length of the record ids.
        changes.patches.push((self.addr + 56, vec![0]));
        Ok(())
    }
}

fn empty_signal_data() -> Vec<u8> {
    let mut block = b"##SD".to_vec();
    block.resize(24, 0);
    block[8] = 24;
    block
}

impl Stream {
    fn new(signal: bool, unit: u64, records: u64, bytes: u64) -> Self {
        Stream {
            signal,
            unit: unit.max(1),
            records,
            bytes,
            blocks: Vec::new(),
            seen: 0,
            done: 0,
            block: 0,
            filled: 0,
            buffer: Vec::new(),
        }
    }

    fn flush(&mut self, output: &mut File) -> Result<(), MdfError> {
        let mut buffer = std::mem::take(&mut self.buffer);
        self.write(&buffer, output)?;
        buffer.clear();
        self.buffer = buffer;
        Ok(())
    }

    /// Write the next `bytes` to their blocks.
    fn write(&mut self, mut bytes: &[u8], output: &mut File) -> Result<(), MdfError> {
        while !bytes.is_empty() {
            let block = self.blocks.get(self.block);
            let block = block.ok_or_else(|| MdfError::InvalidFile("the file changed while it was sorted".into()))?;
            let len = (block.len - self.filled).min(bytes.len() as u64);
            output.seek(SeekFrom::Start(block.addr + 24 + self.filled))?;
            output.write_all(&bytes[..len as usize])?;
            bytes = &bytes[len as usize..];
            self.done += len;
            self.filled += len;
            if self.filled == block.len {
                (self.block, self.filled) = (self.block + 1, 0);
            }
        }
        Ok(())
    }

    /// The address that leads to all blocks, for which a list may be needed.
    fn target(&self, changes: &mut Changes) -> Result<u64, MdfError> {
        match &self.blocks[..] {
            [] => Ok(0),
            [only] => Ok(only.addr),
            blocks => append_list(blocks, self.signal, changes),
        }
    }
}
