//! `repair_file`: files of a recording that crashed. Everything in the file
//! must come back, nothing may come back that was not written, and damaged
//! input must give an error, never a panic.

mod common;

use common::{pad8, put_u64, raw_block, u64_at};
use mf4_rs::blocks::dz_block;
use mf4_rs::cut::cut_mdf_by_time;
use mf4_rs::merge::merge_files;
use mf4_rs::{
    DataType, DecodedValue, FileLayout, Mdf, MdfError, MdfIndex, MdfWriter, RepairReport, repair_file,
    to_column_oriented,
};

/// A path of this test's own: the tests run at the same time.
fn tmp(name: &str) -> String {
    common::tmp(&format!("{}_{name}", std::thread::current().name().unwrap()))
}

/// A directory for thousands of repairs, in memory where possible: every one
/// forces its output onto the disk.
fn fast_dir() -> tempfile::TempDir {
    tempfile::tempdir_in("/dev/shm").unwrap_or_else(|_| tempfile::tempdir().unwrap())
}

/// Bytes of a record without and with a text channel.
const PLAIN: usize = 16;
const TEXT: usize = 24;
/// Records in a full 4 MiB block of plain ones.
const FULL: u64 = (4 * 1024 * 1024 - 24) / PLAIN as u64;

fn value(i: u64) -> Vec<DecodedValue> {
    vec![
        DecodedValue::Float(1.0 + i as f64 / 2.0),
        DecodedValue::UnsignedInteger(i + 1),
    ]
}

fn text(i: u64) -> String {
    "x".repeat(i as usize % 5) + &i.to_string()
}

/// The names of group `g`: itself, its time, its counter and its text channel.
fn names(g: usize) -> [String; 4] {
    ["G", "T", "V", "S"].map(|name| format!("{name}{g}"))
}

/// Add group number `g` to `writer`.
fn add_group(writer: &mut MdfWriter, g: usize, with_text: bool) -> String {
    let [group, time, count, text] = names(g);
    let id = writer.add_channel_group(Some(&group)).unwrap();
    writer.add_time_channel(&id, &time).unwrap();
    writer.add_int_channel(&id, &count).unwrap();
    if with_text {
        writer.add_string_channel(&id, &text).unwrap();
    }
    id
}

fn write_records(writer: &mut MdfWriter, id: &str, with_text: bool, records: std::ops::Range<u64>) {
    for i in records {
        let mut values = value(i);
        if with_text {
            values.push(DecodedValue::String(text(i)));
        }
        writer.write_record(id, &values).unwrap();
    }
}

/// A file with `records` in each group, made by the writer.
fn written(name: &str, groups: usize, with_text: bool, records: u64, finalize: bool) -> String {
    let path = tmp(name);
    let mut writer = MdfWriter::new(&path).unwrap();
    writer.init_mdf_file().unwrap();
    for g in 0..groups {
        let id = add_group(&mut writer, g, with_text);
        writer.start_data_block(&id).unwrap();
        write_records(&mut writer, &id, with_text, 0..records);
        if finalize {
            writer.finish_data_block(&id).unwrap();
        }
    }
    if finalize {
        writer.finalize().unwrap();
    }
    path
}

/// Check that group `g` of the file at `path` holds the first records that
/// were written, and return how many.
fn check_group(path: &str, g: usize, with_text: bool) -> u64 {
    let [group, time, count, texts] = names(g);
    let mdf = Mdf::from_file(path).unwrap();
    let index = MdfIndex::from_file(path).unwrap();
    let records = mdf.group(&group).unwrap().unwrap().record_count;
    assert_eq!(index.group(&group).unwrap().unwrap().record_count, records);
    let expected: Vec<f64> = (0..records).map(|i| 1.0 + i as f64 / 2.0).collect();
    assert!(mdf.values(&time, None).unwrap() == expected, "times of {path}");
    assert!(index.values(&time, None).unwrap() == expected, "times of {path}");
    let expected: Vec<f64> = (0..records).map(|i| i as f64 + 1.0).collect();
    assert!(mdf.values(&count, None).unwrap() == expected, "values of {path}");
    assert!(index.values(&count, None).unwrap() == expected, "values of {path}");
    if with_text {
        let expected: Vec<_> = (0..records).map(|i| Some(DecodedValue::String(text(i)))).collect();
        assert!(mdf.read(&texts, None).unwrap().values == expected, "texts of {path}");
        assert!(index.read(&texts, None).unwrap().values == expected, "texts of {path}");
    }
    records
}

/// Check that the text channel of group `g` has only invalid values.
fn check_lost(path: &str, g: usize, records: u64) {
    let name = &names(g)[3];
    for signal in [
        Mdf::from_file(path).unwrap().read(name, None).unwrap(),
        MdfIndex::from_file(path).unwrap().read(name, None).unwrap(),
    ] {
        assert_eq!(signal.values, vec![None; records as usize]);
        assert_eq!(signal.timestamps.len() as u64, records);
    }
}

/// Repair `path`; the result is marked as finished, has no broken links, and
/// a second repair changes nothing.
fn repaired(path: &str) -> (String, RepairReport) {
    let output = format!("{path}.repaired");
    let report = repair_file(path, &output).unwrap();
    let bytes = std::fs::read(&output).unwrap();
    assert_eq!(&bytes[..8], b"MDF     ");
    assert_eq!(bytes[60..64], [0; 4]);
    FileLayout::from_file(&output).unwrap();
    if common::is_unfinished(&std::fs::read(path).unwrap()) {
        FileLayout::from_file(path).unwrap();
        common::assert_opens_like(path, &output);
    }
    let again = format!("{path}.again");
    let second = repair_file(&output, &again).unwrap();
    assert_eq!((second.records, second.recovered_records), (report.records, 0));
    assert_eq!((second.dropped_bytes, second.lost_channels.len()), (0, 0));
    assert!(bytes == std::fs::read(&again).unwrap());
    (output, report)
}

/// The error of a repair, which must leave `output` as it was.
fn refused(bytes: &[u8]) -> MdfError {
    let (input, output) = (tmp("refused.mf4"), tmp("refused_out.mf4"));
    std::fs::write(&input, bytes).unwrap();
    std::fs::write(&output, "old").unwrap();
    let error = repair_file(&input, &output).unwrap_err();
    assert_eq!(std::fs::read(&output).unwrap(), b"old");
    if common::is_unfinished(bytes) {
        assert!(Mdf::from_file(&input).is_err() && MdfIndex::from_file(&input).is_err());
    }
    error
}

/// Builds a file as the writer that marks unfinished files leaves it.
struct Live {
    bytes: Vec<u8>,
    groups: Vec<LiveGroup>,
}

struct LiveGroup {
    cg: usize,
    data: LiveStream,
    text: LiveStream,
    /// Whether the text of all records goes into the signal data at once.
    records: u64,
}

/// Blocks that are linked from `link`: one, or a chain of `##DL` blocks.
#[derive(Clone, Default)]
struct LiveStream {
    link: usize,
    /// Address and data length of every block, `##DL` blocks so far.
    blocks: Vec<(u64, u64)>,
    lists: Vec<usize>,
}

impl Live {
    fn new(groups: usize, with_text: bool) -> Self {
        let path = tmp("live_metadata.mf4");
        let mut writer = MdfWriter::new(&path).unwrap();
        writer.init_mdf_file().unwrap();
        for g in 0..groups {
            add_group(&mut writer, g, with_text);
        }
        writer.finalize().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[..8].copy_from_slice(b"UnFinMF ");
        bytes[60] = 1;
        let mut live = Live {
            bytes,
            groups: Vec::new(),
        };
        let mut dg = u64_at(&live.bytes, 88) as usize;
        while dg != 0 {
            let cg = u64_at(&live.bytes, dg + 32) as usize;
            let mut cn = u64_at(&live.bytes, cg + 32) as usize;
            while u64_at(&live.bytes, cn + 24) != 0 {
                cn = u64_at(&live.bytes, cn + 24) as usize;
            }
            let size = if with_text { TEXT } else { PLAIN } as u32;
            live.bytes[cg + 96..cg + 100].copy_from_slice(&size.to_le_bytes());
            let stream = |link| LiveStream {
                link,
                ..Default::default()
            };
            live.groups.push(LiveGroup {
                cg,
                data: stream(dg + 40),
                text: stream(cn + 64),
                records: 0,
            });
            dg = u64_at(&live.bytes, dg + 24) as usize;
        }
        live
    }

    fn append(&mut self, block: &[u8]) -> u64 {
        pad8(&mut self.bytes);
        let at = self.bytes.len();
        self.bytes.extend_from_slice(block);
        at as u64
    }

    /// Append a data block to `stream`. Without `publish`, nothing refers to it
    /// or to its list yet.
    fn block(&mut self, mut stream: LiveStream, id: &[u8; 4], data: &[u8], zip: bool, publish: bool) -> LiveStream {
        let size = u32::from_le_bytes(self.bytes[self.groups[0].cg + 96..][..4].try_into().unwrap());
        let columns = (id == b"##DT").then_some(size);
        let mut block = match zip {
            true => dz_block::encode([id[2], id[3]], data, columns),
            false => raw_block(id, &[], data),
        };
        block.truncate(u64_at(&block, 8) as usize);
        let offset: u64 = stream.blocks.iter().map(|b| b.1).sum();
        if stream.blocks.is_empty() {
            let at = self.append(&block);
            stream.blocks.push((at, data.len() as u64));
            if publish {
                put_u64(&mut self.bytes, stream.link, at);
            }
            return stream;
        }
        // The list is in front, so that records follow the block's header.
        pad8(&mut self.bytes);
        let mut named = match stream.lists.is_empty() {
            true => stream.blocks.clone(),
            false => Vec::new(),
        };
        let list_len = 24 + 8 + (named.len() as u64 + 1) * 16 + 8;
        let at = self.bytes.len() as u64 + list_len;
        named.push((at, data.len() as u64));
        let mut links = vec![0];
        links.extend(named.iter().map(|b| b.0));
        let mut fields = vec![0; 4];
        fields.extend((named.len() as u32).to_le_bytes());
        let first = if named.len() > 1 { 0 } else { offset };
        fields.extend(first.to_le_bytes());
        if named.len() > 1 {
            fields.extend(offset.to_le_bytes());
        }
        let list = self.append(&raw_block(b"##DL", &links, &fields));
        assert_eq!(self.append(&block), at);
        stream.blocks.push((at, data.len() as u64));
        let mut target = list;
        if zip && stream.lists.is_empty() {
            target = self.append(&raw_block(b"##HL", &[list], &[0; 8]));
        }
        if publish {
            let from = stream.lists.last().map_or(stream.link, |list| list + 24);
            put_u64(&mut self.bytes, from, target);
        }
        stream.lists.push(list as usize);
        stream
    }

    /// Write `count` records of group `g` as a new block, after one of their
    /// texts if it has any.
    fn write(&mut self, g: usize, count: u64, with_text: bool, zip: bool, publish: bool) {
        let first = self.groups[g].records;
        let (mut records, mut texts) = (Vec::new(), Vec::new());
        let mut offset: u64 = self.groups[g].text.blocks.iter().map(|b| b.1).sum();
        for i in first..first + count {
            records.extend(record(i));
            if with_text {
                records.extend((offset + texts.len() as u64).to_le_bytes());
                texts.extend((text(i).len() as u32).to_le_bytes());
                texts.extend(text(i).as_bytes());
            }
        }
        offset += texts.len() as u64;
        let _ = offset;
        if with_text {
            let stream = self.groups[g].text.clone();
            self.groups[g].text = self.block(stream, b"##SD", &texts, zip, publish);
        }
        let stream = self.groups[g].data.clone();
        self.groups[g].data = self.block(stream, b"##DT", &records, zip, publish);
        self.groups[g].records += count;
        if publish {
            let (cg, total) = (self.groups[g].cg, self.groups[g].records);
            put_u64(&mut self.bytes, cg + 80, total);
        }
    }

    fn save(&self, name: &str) -> String {
        let path = tmp(name);
        std::fs::write(&path, &self.bytes).unwrap();
        path
    }
}

/// The bytes of plain record number `i`.
fn record(i: u64) -> Vec<u8> {
    let mut bytes = (1.0 + i as f64 / 2.0).to_le_bytes().to_vec();
    bytes.extend((i + 1).to_le_bytes());
    bytes
}

/// The first position of `id` in `bytes`.
fn find(bytes: &[u8], id: &[u8; 4]) -> Option<usize> {
    (0..bytes.len() - 4).step_by(8).find(|&at| &bytes[at..at + 4] == id)
}

// ---------------------------------------------------------------------------
// Files of version 7.0.0 and earlier: a writer that is dropped
// ---------------------------------------------------------------------------

/// Turn a file into what version 7.0.0 left behind, whichever writer made it.
fn as_version_7(path: &str) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[..8].copy_from_slice(b"MDF     ");
    bytes[60..64].fill(0);
    std::fs::write(path, bytes).unwrap();
}

/// A version 7 file with `blocks` of so many records each: only the first
/// block is linked, the last does not know its length, and nothing is counted.
fn version_7(name: &str, blocks: &[u64]) -> String {
    let mut live = Live::new(1, false);
    let mut first = 0;
    for (i, &count) in blocks.iter().enumerate() {
        let data: Vec<u8> = (first..first + count).flat_map(record).collect();
        let at = live.append(&raw_block(b"##DT", &[], &data)) as usize;
        if i == 0 {
            let link = live.groups[0].data.link;
            put_u64(&mut live.bytes, link, at as u64);
        }
        if i + 1 == blocks.len() {
            put_u64(&mut live.bytes, at + 8, 24);
        }
        first += count;
    }
    let path = live.save(name);
    as_version_7(&path);
    path
}

#[test]
fn a_dropped_writer_loses_nothing() {
    let path = written("dropped.mf4", 1, false, 250_000, false);
    let (output, report) = repaired(&path);
    assert_eq!(check_group(&output, 0, false), 250_000);
    assert_eq!(report.records, 250_000);
    assert_eq!(report.dropped_bytes, 0);
    assert!(report.lost_channels.is_empty());

    // A killed process also loses what was in the 1 MiB buffer.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.truncate(bytes.len() >> 20 << 20);
    std::fs::write(&path, &bytes).unwrap();
    let (output, report) = repaired(&path);
    let on_disk = (bytes.len() - find(&bytes, b"##DT").unwrap() - 24) as u64 / PLAIN as u64;
    assert_eq!(check_group(&output, 0, false), on_disk);
    assert_eq!(report.records, on_disk);
}

#[test]
fn unlisted_blocks_of_version_7_are_found() {
    let path = version_7("version_7.mf4", &[FULL, FULL, FULL, 1000]);
    // Half a record at the end.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(&record(5)[..9]);
    std::fs::write(&path, bytes).unwrap();
    let (output, report) = repaired(&path);
    assert_eq!(check_group(&output, 0, false), 3 * FULL + 1000);
    assert_eq!(report.records, 3 * FULL + 1000);
    assert_eq!(report.recovered_records, 2 * FULL + 1000);
    assert_eq!(report.dropped_bytes, 9);

    // One block, shorter than the smallest unit of anything.
    let (output, report) = repaired(&version_7("version_7_one.mf4", &[1]));
    assert_eq!(check_group(&output, 0, false), 1);
    assert_eq!(report.recovered_records, 1);
}

#[test]
fn text_that_was_never_written_is_reported() {
    // Written by hand, as later writers do write it.
    let mut live = Live::new(1, true);
    live.write(0, 1000, true, false, true);
    let link = live.groups[0].text.link;
    let sd = find(&live.bytes, b"##SD").unwrap();
    let dt = live.groups[0].data.blocks[0].0 as usize;
    // Take the signal data out of the file.
    live.bytes.drain(sd..dt);
    let (cg, data) = (live.groups[0].cg, live.groups[0].data.link);
    put_u64(&mut live.bytes, cg + 80, 0);
    put_u64(&mut live.bytes, data, sd as u64);
    for (placeholder, own_mark) in [(1, false), (0, false), (0, true)] {
        put_u64(&mut live.bytes, link, placeholder);
        let path = live.save("lost_text.mf4");
        if !own_mark {
            as_version_7(&path);
        }
        let (output, report) = repaired(&path);
        assert_eq!(report.records, 1000);
        assert_eq!(report.lost_channels, ["S0"]);
        assert_eq!(check_group(&output, 0, false), 1000);
        check_lost(&output, 0, 1000);
    }
}

#[test]
fn blocks_are_not_guessed_to_belong_to_a_group() {
    // Two open groups of version 7 that take turns.
    let mut live = Live::new(2, false);
    for g in [0, 1, 0, 1] {
        let first = live.groups[g].records;
        let data: Vec<u8> = (first..first + 100).flat_map(record).collect();
        let at = live.append(&raw_block(b"##DT", &[], &data));
        if first == 0 {
            let link = live.groups[g].data.link;
            put_u64(&mut live.bytes, link, at);
        }
        live.groups[g].records += 100;
    }
    let path = live.save("two_open.mf4");
    as_version_7(&path);
    let (output, report) = repaired(&path);
    assert_eq!([0, 1].map(|g| check_group(&output, g, false)), [100, 100]);
    assert_eq!(report.records, 200);
    assert_eq!(report.dropped_bytes, 2 * (100 * PLAIN as u64 + 24));

    // The first group is finished: only the second can own more blocks.
    let cg = live.groups[0].cg;
    put_u64(&mut live.bytes, cg + 80, 100);
    let mut bytes = live.bytes.clone();
    // Its own second block is gone: number the records as the second group's.
    let third = (0..bytes.len() - 4)
        .step_by(8)
        .filter(|&at| &bytes[at..at + 4] == b"##DT")
        .nth(2)
        .unwrap();
    let block = 100 * PLAIN + 24;
    bytes.drain(third..third + block);
    let path = tmp("one_open.mf4");
    std::fs::write(&path, bytes).unwrap();
    as_version_7(&path);
    let (output, report) = repaired(&path);
    assert_eq!([0, 1].map(|g| check_group(&output, g, false)), [100, 200]);
    assert_eq!((report.recovered_records, report.dropped_bytes), (100, 0));
}

// ---------------------------------------------------------------------------
// Files with the mark of an unfinished one
// ---------------------------------------------------------------------------

/// Two groups that take turns, with their last blocks not listed yet, and
/// records behind the last one.
fn live_file(with_text: bool, zip: bool) -> Live {
    let mut live = Live::new(2, with_text);
    for (g, count) in [(0, 30), (1, 20), (0, 10), (1, 25), (0, 30)] {
        live.write(g, count, with_text, zip, true);
    }
    live.write(1, 7, with_text, zip, false);
    live.write(0, 11, with_text, zip, false);
    live
}

#[test]
fn unlisted_blocks_and_records_are_added() {
    for (with_text, zip) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut live = live_file(with_text, zip);
        let mut extra = 0;
        if !with_text && !zip {
            // Records of the last block that its length does not cover.
            let last = live.groups[0].data.blocks.last().unwrap().0;
            put_u64(&mut live.bytes, last as usize + 8, 24);
            for i in live.groups[0].records..live.groups[0].records + 3 {
                live.bytes.extend(record(i));
            }
            live.bytes.extend_from_slice(&[7; 5]);
            extra = 3;
        }
        let (output, report) = repaired(&live.save("live.mf4"));
        let counts = [0, 1].map(|g| check_group(&output, g, with_text));
        assert_eq!(counts, [81 + extra, 52], "text {with_text}, zip {zip}");
        assert_eq!(report.records, 133 + extra);
        assert_eq!(report.recovered_records, 18 + extra);
        assert_eq!(report.dropped_bytes, if extra > 0 { 5 } else { 0 });
        assert!(report.lost_channels.is_empty());
    }
}

/// A group of one byte channel with records of `size` bytes.
fn byte_group(writer: &mut MdfWriter, name: &str, size: u32) -> String {
    let id = writer.add_channel_group(Some(name)).unwrap();
    let channel = writer.add_channel_with(&id, None, |ch| {
        ch.name = Some(name.to_string());
        ch.data_type = DataType::ByteArray;
        ch.bit_count = size * 8;
    });
    channel.unwrap();
    writer.start_data_block(&id).unwrap();
    id
}

fn write_bytes(writer: &mut MdfWriter, id: &str, records: &[Vec<u8>]) {
    for record in records {
        let value = DecodedValue::ByteArray(record.clone());
        writer.write_record(id, &[value]).unwrap();
    }
}

/// Check that channel `name` starts with `records` and return how many it has.
fn check_bytes(path: &str, name: &str, records: &[Vec<u8>]) -> usize {
    let values = Mdf::from_file(path).unwrap().read(name, None).unwrap().values;
    assert!(values.len() <= records.len());
    for (i, (value, record)) in values.iter().zip(records).enumerate() {
        assert_eq!(
            value,
            &Some(DecodedValue::ByteArray(record.clone())),
            "{name}, record {i}"
        );
    }
    values.len()
}

fn new_writer(path: &str) -> MdfWriter {
    let mut writer = MdfWriter::new(path).unwrap();
    writer.init_mdf_file().unwrap();
    writer
}

#[test]
fn a_second_repair_gives_no_blocks_to_an_idle_group() {
    // The blocks behind the flush may be of either busy group. The idle one is
    // the only one that could take them after the first repair.
    let path = tmp("idle.mf4");
    let mut writer = new_writer(&path);
    let ids = [0, 1, 2].map(|g| add_group(&mut writer, g, false));
    ids.iter().for_each(|id| writer.start_data_block(id).unwrap());
    write_records(&mut writer, &ids[0], false, 0..100);
    write_records(&mut writer, &ids[1], false, 0..50);
    writer.flush(false).unwrap();
    write_records(&mut writer, &ids[0], false, 100..200);
    write_records(&mut writer, &ids[1], false, 50..80);
    write_records(&mut writer, &ids[0], false, 200..210);
    drop(writer);
    let (output, report) = repaired(&path);
    assert_eq!([0, 1, 2].map(|g| check_group(&output, g, false)), [100, 50, 0]);
    assert!(report.dropped_bytes >= 140 * PLAIN as u64);
}

#[test]
fn a_finished_file_with_an_idle_group_and_unused_blocks_is_copied() {
    for (with_text, compress) in [(false, false), (true, false), (false, true), (true, true)] {
        for idle_last in [false, true] {
            let path = tmp("unused.mf4");
            let mut writer = new_writer(&path);
            writer.set_compression(compress).unwrap();
            let ids = [0, 1, 2].map(|g| add_group(&mut writer, g, with_text));
            ids.iter().for_each(|id| writer.start_data_block(id).unwrap());
            for i in 0..30 {
                write_records(&mut writer, &ids[0], with_text, i..i + 1);
                write_records(&mut writer, &ids[2 - usize::from(idle_last)], with_text, i..i + 1);
                if i % 7 == 0 {
                    writer.flush(false).unwrap();
                }
            }
            writer.finalize().unwrap();
            assert_eq!(assert_copied(&path).records, 60);
        }
    }
}

#[test]
fn records_that_look_like_blocks() {
    // Another MF4 file in pieces, and text that starts like a block.
    let file = std::fs::read(written("embedded.mf4", 2, true, 40, true)).unwrap();
    let piece = |bytes: &[u8]| {
        let mut record = bytes.to_vec();
        record.resize(64, 0);
        record
    };
    let mut records: Vec<Vec<u8>> = (1..=50).map(|i| vec![i; 64]).collect();
    records.push(piece(b"##INIT sequence"));
    records.push(piece(b"##"));
    records.extend(file.chunks(64).map(piece));
    records.extend((1..=50).map(|i| vec![i; 64]));
    let count = records.len();

    let path = tmp("embedded_live.mf4");
    let mut block = Vec::new();
    for flushed in [0, 50, 51, 52, 60] {
        let mut writer = new_writer(&path);
        let id = byte_group(&mut writer, "B", 64);
        write_bytes(&mut writer, &id, &records[..flushed]);
        writer.flush(false).unwrap();
        write_bytes(&mut writer, &id, &records[flushed..]);
        drop(writer);
        let (output, report) = repaired(&path);
        assert_eq!(check_bytes(&output, "B", &records), count, "{flushed} flushed");
        assert_eq!(
            (report.recovered_records, report.dropped_bytes),
            ((count - flushed) as u64, 0)
        );
        if flushed == 0 {
            block = std::fs::read(&path).unwrap();
        }
    }

    // One group of version 7: nothing else can follow its last block.
    std::fs::write(&path, &block).unwrap();
    as_version_7(&path);
    let (output, _) = repaired(&path);
    assert_eq!(check_bytes(&output, "B", &records), count);

    // With two, records could be blocks of the other group. Fewer records are
    // all right, wrong ones are not.
    let mut writer = new_writer(&path);
    let id = byte_group(&mut writer, "B", 64);
    let other = byte_group(&mut writer, "C", 16);
    let others: Vec<Vec<u8>> = (1..=9).map(|i| vec![i; 16]).collect();
    write_bytes(&mut writer, &other, &others);
    write_bytes(&mut writer, &id, &records);
    drop(writer);
    let mut bytes = std::fs::read(&path).unwrap();
    // That version did not correct the length and the count of the first one.
    let dg = u64_at(&bytes, u64_at(&bytes, 88) as usize + 24) as usize;
    let dt = u64_at(&bytes, dg + 40) as usize;
    put_u64(&mut bytes, dt + 8, 24);
    let cg = u64_at(&bytes, dg + 32) as usize;
    put_u64(&mut bytes, cg + 80, 0);
    std::fs::write(&path, bytes).unwrap();
    as_version_7(&path);
    let (output, report) = repaired(&path);
    assert!(check_bytes(&output, "B", &records) >= 50);
    assert_eq!(check_bytes(&output, "C", &others), 9);
    assert!(report.dropped_bytes > 0);
}

#[test]
fn a_file_that_ends_like_a_block_header() {
    // The last block may be of either group. That a `#` follows 32 bytes of it
    // does not prove that it has a length that only the first one can have.
    let mut live = Live::new(1, false);
    let path = tmp("sign.mf4");
    let mut writer = new_writer(&path);
    byte_group(&mut writer, "A", 16);
    byte_group(&mut writer, "B", 24);
    drop(writer);
    live.bytes = std::fs::read(&path).unwrap();
    for (dg, size) in [(u64_at(&live.bytes, 88) as usize, 16), (0, 24)] {
        let dg = if dg == 0 {
            u64_at(&live.bytes, u64_at(&live.bytes, 88) as usize + 24) as usize
        } else {
            dg
        };
        let at = live.append(&raw_block(b"##DT", &[], &vec![size as u8; size]));
        put_u64(&mut live.bytes, dg + 40, at);
    }
    let block = live.append(&raw_block(b"##DT", &[], &[24; 32])) as usize;
    put_u64(&mut live.bytes, block + 8, 24);
    live.bytes.push(b'#');
    let path = live.save("sign_cut.mf4");
    as_version_7(&path);
    let (output, _) = repaired(&path);
    assert_eq!(check_bytes(&output, "A", &[vec![16; 16]]), 1);
    assert_eq!(check_bytes(&output, "B", &[vec![24; 24]]), 1);
}

#[test]
fn small_records_of_zeros_stay_in_their_place() {
    let path = tmp("small.mf4");
    let mut writer = new_writer(&path);
    let small = byte_group(&mut writer, "A", 4);
    let large = byte_group(&mut writer, "B", 20);
    let records: Vec<Vec<u8>> = [1, 2, 3, 0, 5, 6, 7].map(|i| vec![i; 4]).to_vec();
    let others: Vec<Vec<u8>> = [1, 2].map(|i| vec![i; 20]).to_vec();
    write_bytes(&mut writer, &small, &records[..2]);
    writer.flush(false).unwrap();
    write_bytes(&mut writer, &small, &records[2..4]);
    write_bytes(&mut writer, &large, &others[..1]);
    write_bytes(&mut writer, &small, &records[4..]);
    write_bytes(&mut writer, &large, &others[1..]);
    drop(writer);
    let (output, _) = repaired(&path);
    assert!(check_bytes(&output, "A", &records) >= 4);
    check_bytes(&output, "B", &others);
}

#[test]
fn many_groups_and_blocks_take_no_time() {
    let path = tmp("many.mf4");
    let mut writer = new_writer(&path);
    let ids: Vec<String> = (0..4000).map(|_| byte_group(&mut writer, "B", 8)).collect();
    drop(writer);
    assert_eq!(ids.len(), 4000);
    let mut bytes = std::fs::read(&path).unwrap();
    for _ in 0..40_000 {
        bytes.extend(raw_block(b"##DT", &[], &[7; 8]));
    }
    std::fs::write(&path, bytes).unwrap();
    let start = std::time::Instant::now();
    let report = repair_file(&path, &format!("{path}.repaired")).unwrap();
    // One look at every group for each block takes a minute in a debug build.
    assert!(start.elapsed().as_secs() < 15, "{:?}", start.elapsed());
    assert_eq!((report.records, report.dropped_bytes), (0, 40_000 * 32));
}

#[test]
fn a_cut_list_is_written_anew_in_its_old_place() {
    // The list of a finished file is its last block. The new one goes to the
    // same address, so no link changes.
    let path = tmp("list.mf4");
    let mut writer = new_writer(&path);
    let ids = [0, 1].map(|g| add_group(&mut writer, g, false));
    ids.iter().for_each(|id| writer.start_data_block(id).unwrap());
    for i in 0..20 {
        ids.iter()
            .for_each(|id| write_records(&mut writer, id, false, i..i + 1));
    }
    writer.finalize().unwrap();
    let bytes = std::fs::read(path).unwrap();
    for missing in 1..30 {
        let path = tmp("list_cut.mf4");
        std::fs::write(&path, &bytes[..bytes.len() - missing]).unwrap();
        let (output, _) = repaired(&path);
        assert_eq!([0, 1].map(|g| check_group(&output, g, false)), [20, 20]);
    }
}

#[test]
fn blocks_that_overlap_do_not_panic() {
    // A list, or a second group's data, inside the header of a block.
    let mut live = Live::new(2, false);
    live.write(0, 10, false, false, true);
    live.write(1, 10, false, false, true);
    let first = live.groups[0].data.blocks[0].0;
    for (at, distance) in (8..=24).step_by(8).flat_map(|d| [(16, d), (0, d)]) {
        let mut bytes = live.bytes.clone();
        let inside = (first + distance) as usize;
        bytes[inside..inside + 24].copy_from_slice(&raw_block(b"##DT", &[], &[])[..24]);
        bytes[60] |= at as u8 >> 2;
        put_u64(&mut bytes, live.groups[1].data.link, first + distance);
        for own_mark in [true, false] {
            let path = tmp("overlap.mf4");
            std::fs::write(&path, &bytes).unwrap();
            if !own_mark {
                as_version_7(&path);
            }
            let _ = repair_file(&path, &format!("{path}.repaired"));
        }
    }
}

#[test]
fn a_file_without_its_header_is_named() {
    let whole = Live::new(1, false).bytes;
    for bytes in [&b""[..], &whole[..10], &whole[..64], &whole[..167], &[0; 5000]] {
        let error = refused(bytes);
        assert!(
            matches!(&error, MdfError::InvalidFile(text)
            if text.contains("refused.mf4") && text.contains("never written")),
            "{error}"
        );
    }
}

#[test]
fn records_without_their_text_are_dropped() {
    for zip in [false, true] {
        let mut live = live_file(true, zip);
        // Three records refer to text that was still in memory.
        let offset: u64 = live.groups[0].text.blocks.iter().map(|b| b.1).sum();
        let mut data = Vec::new();
        for i in 0..3 {
            data.extend(record(81 + i));
            data.extend((offset + i * 9).to_le_bytes());
        }
        let stream = live.groups[0].data.clone();
        live.groups[0].data = live.block(stream, b"##DT", &data, zip, false);
        let (output, report) = repaired(&live.save("no_text.mf4"));
        assert_eq!([0, 1].map(|g| check_group(&output, g, true)), [81, 52]);
        assert!(report.dropped_bytes >= 72 || zip);

        // Only a part of the block has to go.
        let mut live = Live::new(1, true);
        live.write(0, 50, true, zip, true);
        let texts = live.groups[0].text.blocks[0].1;
        let mut data = Vec::new();
        for i in 0..10u64 {
            // The first four share the texts of earlier records.
            data.extend(record(50 + i));
            data.extend((if i < 4 { 0 } else { texts + i }).to_le_bytes());
        }
        let stream = live.groups[0].data.clone();
        live.block(stream, b"##DT", &data, zip, true);
        let (output, report) = repaired(&live.save("part_text.mf4"));
        assert_eq!(report.records, 54);
        assert_eq!(report.dropped_bytes, 6 * TEXT as u64);
        assert_eq!(check_group(&output, 0, false), 54);
        assert_eq!(
            Mdf::from_file(&output).unwrap().read("S0", None).unwrap().values.len(),
            54
        );
    }
}

#[test]
fn zeros_at_the_end_are_not_records() {
    // A file made with `new_mmap`: zeros up to the size asked for.
    for zeros in [15usize, 16, 100_000_000] {
        let mut live = Live::new(1, false);
        live.write(0, 100, false, false, true);
        live.write(0, 100, false, false, true);
        for i in 200..205 {
            live.bytes.extend(record(i));
        }
        live.bytes.resize(live.bytes.len() + zeros, 0);
        let (output, report) = repaired(&live.save("zeros.mf4"));
        assert_eq!(check_group(&output, 0, false), 205);
        assert_eq!((report.recovered_records, report.dropped_bytes), (5, zeros as u64));
        assert!(std::fs::metadata(&output).unwrap().len() < 10_000);
    }

    // Published records are kept, whatever they hold.
    let mut live = Live::new(1, false);
    let stream = live.groups[0].data.clone();
    live.block(stream, b"##DT", &[0; 5 * PLAIN], false, true);
    let (_, report) = repaired(&live.save("published_zeros.mf4"));
    assert_eq!(report.records, 5);
}

#[test]
fn an_incomplete_compressed_block_is_dropped() {
    let mut live = Live::new(1, false);
    live.write(0, 100, false, true, true);
    live.write(0, 100, false, true, true);
    let before = live.bytes.len();
    live.write(0, 100, false, true, true);
    let cut = live.bytes.len() - 10;
    let mut zeroed = live.bytes.clone();
    zeroed[cut - 100..].fill(0);
    for bytes in [live.bytes[..cut].to_vec(), zeroed] {
        let path = tmp("zip_cut.mf4");
        std::fs::write(&path, bytes).unwrap();
        let (output, report) = repaired(&path);
        assert_eq!(check_group(&output, 0, false), 200);
        assert_eq!(report.records, 200);
        assert!(report.dropped_bytes > 0 && report.dropped_bytes < (live.bytes.len() - before) as u64);
    }
}

#[test]
fn a_new_file_without_records_is_finished() {
    let (output, report) = repaired(&Live::new(2, true).save("no_records.mf4"));
    assert_eq!([0, 1].map(|g| check_group(&output, g, true)), [0, 0]);
    assert_eq!(report, RepairReport::default());
}

// ---------------------------------------------------------------------------
// Files of other recorders
// ---------------------------------------------------------------------------

#[test]
fn files_of_other_recorders() {
    let mut live = Live::new(1, false);
    live.write(0, 100, false, false, true);
    live.write(0, 100, false, false, true);
    live.bytes[16..24].copy_from_slice(b"Other   ");
    let cg = live.groups[0].cg;
    put_u64(&mut live.bytes, cg + 80, 0);

    // Counters only: the lists are right as they are.
    let (output, report) = repaired(&live.save("other_counts.mf4"));
    assert_eq!(check_group(&output, 0, false), 200);
    assert_eq!((report.records, report.dropped_bytes), (200, 0));

    // The last block may have any length, and the last list a missing link.
    let last = live.groups[0].data.blocks[1].0;
    let list = live.groups[0].data.lists[0];
    for length in [0, 24, 1 << 40, u64::MAX] {
        let mut other = live.bytes.clone();
        other[60] = 0b101;
        put_u64(&mut other, last as usize + 8, length);
        let path = tmp("other_length.mf4");
        std::fs::write(&path, &other).unwrap();
        let (output, _) = repaired(&path);
        assert_eq!(check_group(&output, 0, false), 200);
    }
    let mut other = live.bytes.clone();
    other[60] = 0b10101;
    put_u64(&mut other, list + 40, 0);
    let path = tmp("other_list.mf4");
    std::fs::write(&path, &other).unwrap();
    let (output, report) = repaired(&path);
    assert_eq!(check_group(&output, 0, false), 200);
    assert_eq!(report.recovered_records, 100);

    // Everything else is refused, saying why.
    for (at, value, reason) in [
        (60, 0b10, "sample reductions"),
        (60, 0b1000, "sample reduction data"),
        (60, 0b100_0000, "offsets"),
        (62, 1, "custom"),
    ] {
        let mut other = live.bytes.clone();
        other[at] = value;
        let error = refused(&other);
        assert!(matches!(error, MdfError::Unsupported(_)));
        assert!(error.to_string().contains(reason), "{error}");
    }

    // An unsorted file: the second channel group moves to the first data group.
    let mut two = Live::new(2, false);
    two.write(0, 10, false, false, true);
    let second = two.groups[1].cg as u64;
    let first = two.groups[0].cg;
    put_u64(&mut two.bytes, first + 24, second);
    let error = refused(&two.bytes);
    assert!(
        matches!(&error, MdfError::Unsupported(m) if m.contains("record ids")),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// Whole files, and files that are cut off
// ---------------------------------------------------------------------------

fn assert_copied(path: &str) -> RepairReport {
    let output = format!("{path}.copy");
    let report = repair_file(path, &output).unwrap();
    assert!(std::fs::read(path).unwrap() == std::fs::read(&output).unwrap());
    assert_eq!((report.recovered_records, report.dropped_bytes), (0, 0));
    assert!(report.lost_channels.is_empty());
    report
}

#[test]
fn a_finished_file_is_copied() {
    for (with_text, records) in [(false, 0), (true, 0), (true, 100), (false, 600_000)] {
        let path = written("finished.mf4", 2, with_text, records, true);
        assert_eq!(assert_copied(&path).records, 2 * records);
    }

    // An empty group whose block is the last, in a preallocated file, and a
    // group that was never started.
    let path = tmp("finished_mmap.mf4");
    let mut writer = MdfWriter::new_mmap(&path, 1 << 20).unwrap();
    writer.init_mdf_file().unwrap();
    let first = add_group(&mut writer, 0, true);
    let second = add_group(&mut writer, 1, false);
    add_group(&mut writer, 2, true);
    writer.start_data_block(&first).unwrap();
    write_records(&mut writer, &first, true, 0..100);
    writer.finish_data_block(&first).unwrap();
    writer.start_data_block(&second).unwrap();
    writer.finalize().unwrap();
    assert_eq!(assert_copied(&path).records, 100);

    // A column-oriented file is not looked into, unless it is cut off.
    let columns = tmp("columns.mf4");
    to_column_oriented(written("rows.mf4", 1, true, 500, true), &columns, &Default::default()).unwrap();
    assert_copied(&columns);
    let bytes = std::fs::read(&columns).unwrap();
    refused(&bytes[..bytes.len() - 100]);
}

#[test]
fn the_output_can_be_the_input() {
    let path = version_7("in_place.mf4", &[FULL, 500]);
    let opened = Mdf::from_file(&path).unwrap();
    let report = repair_file(&path, &path).unwrap();
    assert_eq!(report.records, FULL + 500);
    assert_eq!(check_group(&path, 0, false), FULL + 500);
    // The mapping of the old file is not affected.
    assert_eq!(opened.values("V0", None).unwrap().len() as u64, FULL);
}

#[test]
fn what_is_no_repairable_file_is_refused() {
    assert!(matches!(refused(&[b'x'; 500]), MdfError::FileIdentifierError(_)));
    let mut old = Live::new(1, false).bytes;
    old[8..12].copy_from_slice(b"3.30");
    assert!(matches!(refused(&old), MdfError::FileVersioningError(_)));
    assert!(repair_file("/nonexistent/input.mf4", &tmp("none.mf4")).is_err());
    // The flags of MDF 4.00 do not tell what is missing.
    old[8..12].copy_from_slice(b"4.00");
    old[28..30].copy_from_slice(&400u16.to_le_bytes());
    assert!(refused(&old).to_string().contains("4.00"));
}

/// What cannot read such a file says what to do.
#[test]
fn tools_point_to_the_repair() {
    let path = live_file(false, false).save("not_finished.mf4");
    let bytes = std::fs::read(&path).unwrap();
    let output = tmp("not_finished_out.mf4");
    let mut reader = common::Bytes(bytes.clone());
    let size = bytes.len() as u64;
    for error in [
        cut_mdf_by_time(&path, &output, 0.0, 1.0).unwrap_err(),
        merge_files(&output, &path, &path).unwrap_err(),
        to_column_oriented(&path, &output, &Default::default()).unwrap_err(),
        MdfIndex::from_bytes(bytes).unwrap_err(),
        MdfIndex::from_range_reader(&mut reader, size).unwrap_err(),
    ] {
        assert!(error.to_string().contains("repair_file"), "{error}");
    }
    assert!(std::fs::metadata(&output).is_err());
}

/// Repair the first `length` bytes for every one of `lengths`: an error, or a
/// file with the first records that were written.
fn check_cut(bytes: &[u8], groups: usize, with_text: bool, lengths: impl Iterator<Item = usize>) {
    let dir = fast_dir();
    let [path, output] = ["cut.mf4", "repaired.mf4"].map(|f| dir.path().join(f).to_str().unwrap().to_owned());
    let metadata = [b"##SD", b"##DT", b"##DZ"]
        .iter()
        .filter_map(|id| find(bytes, id))
        .min();
    let mut before = 0;
    for length in lengths {
        std::fs::write(&path, &bytes[..length]).unwrap();
        let report = match repair_file(&path, &output) {
            Ok(report) => report,
            Err(e) => {
                assert!(length < metadata.unwrap(), "{length} of {} bytes: {e}", bytes.len());
                if common::is_unfinished(&bytes[..length]) {
                    assert!(Mdf::from_file(&path).is_err(), "{length} bytes: {e}");
                }
                continue;
            }
        };
        if common::is_unfinished(bytes) {
            common::assert_opens_like(&path, &output);
        }
        let mdf = Mdf::from_file(&output).unwrap();
        let mut records = 0;
        for g in 0..groups.min(mdf.groups().unwrap().len()) {
            let lost = report.lost_channels.contains(&names(g)[3]);
            let count = check_group(&output, g, with_text && !lost);
            if lost {
                check_lost(&output, g, count);
            }
            records += count;
        }
        assert_eq!(report.records, records, "{length} bytes");
        // More bytes never give fewer records, but for those whose text may
        // turn up only in part.
        assert!(records >= before || with_text, "{length} bytes");
        before = records;
    }
}

#[test]
fn a_file_cut_off_anywhere() {
    for (with_text, zip) in [(false, false), (true, false), (false, true), (true, true)] {
        let bytes = live_file(with_text, zip).bytes;
        check_cut(&bytes, 2, with_text, 0..=bytes.len());
    }
    // Finished files, whose lists and counts are at the end or in front.
    for with_text in [false, true] {
        let bytes = std::fs::read(written("cut_finished.mf4", 1, with_text, 40, true)).unwrap();
        check_cut(&bytes, 1, with_text, 0..=bytes.len());
    }
}

#[test]
fn a_large_file_cut_off() {
    let bytes = std::fs::read(version_7("cut_version_7.mf4", &[FULL, FULL, 1000])).unwrap();
    let second = bytes.len() - 1000 * PLAIN - 24 - FULL as usize * PLAIN - 24 - 8;
    let near_blocks = [second, bytes.len() - 1000 * PLAIN - 60]
        .into_iter()
        .flat_map(|at| at..at + 100);
    let mut lengths: Vec<usize> = (0..bytes.len()).step_by(1_234_567).chain(near_blocks).collect();
    lengths.sort_unstable();
    check_cut(&bytes, 1, false, lengths.into_iter());

    let mut live = Live::new(1, true);
    (0..3).for_each(|_| live.write(0, 60_000, true, false, true));
    live.write(0, 60_000, true, false, false);
    let bytes = live.bytes;
    check_cut(&bytes, 1, true, (0..=bytes.len()).step_by(377_777));
}

#[test]
fn damaged_bytes_never_panic() {
    let dir = fast_dir();
    let [path, output] = ["flipped.mf4", "repaired.mf4"].map(|f| dir.path().join(f).to_str().unwrap().to_owned());
    let mut seed = 7u64;
    let mut random = move |below: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize % below
    };
    let version_7 = std::fs::read(version_7("flip_v7.mf4", &[20, 20, 20])).unwrap();
    let mut other = live_file(false, false).bytes;
    other[16..24].copy_from_slice(b"Other   ");
    other[60] = 0b10101;
    let mut files = vec![version_7, other];
    files.extend([(true, false), (true, true)].map(|(t, z)| live_file(t, z).bytes));
    for bytes in files {
        // Every link and length of the file, and random bytes.
        let words = (64..bytes.len() / 8 * 8).step_by(8);
        let small = words.clone().filter(|&at| u64_at(&bytes, at) != 0);
        let mut cases: Vec<(usize, u64)> = Vec::new();
        for at in small {
            for value in [0, 1, 24, 64, u64::MAX, u64::MAX - 7, bytes.len() as u64, at as u64] {
                cases.push((at, value));
            }
        }
        for _ in 0..500 {
            let at = random(bytes.len() / 8) * 8;
            cases.push((at, u64_at(&bytes, at) ^ (1 << random(64))));
            cases.push((at, random(bytes.len()) as u64 / 8 * 8));
        }
        for (at, value) in cases {
            let mut damaged = bytes.clone();
            put_u64(&mut damaged, at, value);
            std::fs::write(&path, &damaged).unwrap();
            eprintln!("CASE {at} {value} {}", bytes.len());
            if repair_file(&path, &output).is_ok() {
                assert!(std::fs::metadata(&output).unwrap().len() < 2 * bytes.len() as u64 + 1000);
                if common::is_unfinished(&damaged) {
                    common::assert_opens_like(&path, &output);
                }
            } else {
                assert!(!common::is_unfinished(&damaged) || Mdf::from_file(&path).is_err());
            }
        }
    }
}

#[test]
fn data_types_other_than_numbers_and_text() {
    // A byte channel is lost like a text channel, named in the report.
    let path = tmp("bytes.mf4");
    let mut writer = MdfWriter::new(&path).unwrap();
    writer.init_mdf_file().unwrap();
    let group = writer.add_channel_group(Some("G")).unwrap();
    writer.add_time_channel(&group, "T").unwrap();
    writer.add_channel(&group, "B", DataType::ByteArray).unwrap();
    writer.start_data_block(&group).unwrap();
    for i in 0..10 {
        let bytes = DecodedValue::ByteArray(vec![i; 3]);
        writer
            .write_record(&group, &[DecodedValue::Float(f64::from(i) + 1.0), bytes])
            .unwrap();
    }
    drop(writer);
    let (output, report) = repaired(&path);
    assert_eq!(report.records, 10);
    let values = Mdf::from_file(&output).unwrap().read("B", None).unwrap().values;
    assert_eq!(values.iter().any(Option::is_none), !report.lost_channels.is_empty());
}
