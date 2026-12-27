//! A file must show its records while it is being written, never refer to bytes
//! that are not there, and be marked as unfinalized until it is complete.

mod common;

use common::{tmp, u64_at};
use mf4_rs::blocks::common::DataType;
use mf4_rs::error::MdfError;
use mf4_rs::{ByteRangeReader, ColumnData, DecodedValue, Mdf, MdfIndex, MdfWriter, ReadOptions};
use std::cell::RefCell;
use std::io::{Cursor, Seek, SeekFrom, Write};
use std::rc::Rc;

const BLOCK: usize = 4 * 1024 * 1024;

fn float(v: f64) -> DecodedValue {
    DecodedValue::Float(v)
}

fn is_marked(file: &[u8]) -> bool {
    match (&file[..8], &file[60..64]) {
        (b"UnFinMF ", [1, 0, 0, 0]) => true,
        (b"MDF     ", [0, 0, 0, 0]) => false,
        other => panic!("unexpected identification: {other:?}"),
    }
}

/// The addresses of the `id` blocks of the data that the link field at `link`
/// leads to. Checks that every block on the way is whole, and that the lists
/// give the right offsets.
fn data_blocks(file: &[u8], link: usize, id: &[u8]) -> Vec<usize> {
    let whole = |at: usize, id: &[u8]| {
        assert!(
            at.is_multiple_of(8) && at + 24 <= file.len(),
            "link to {at} of {}",
            file.len()
        );
        assert_eq!(&file[at..at + 4], id, "block at {at}");
        let end = at + u64_at(file, at + 8) as usize;
        assert!(end <= file.len(), "the block at {at} ends at {end} of {}", file.len());
    };
    let data = u64_at(file, link) as usize;
    if data == 0 {
        return Vec::new();
    }
    if &file[data..data + 4] == id {
        whole(data, id);
        return vec![data];
    }
    let (mut blocks, mut list, mut offset) = (Vec::new(), data, 0);
    while list != 0 {
        whole(list, b"##DL");
        let count = u64_at(file, list + 16) as usize - 1;
        let details = list + 32 + 8 * count;
        for i in 0..count {
            let block = u64_at(file, list + 32 + 8 * i) as usize;
            whole(block, id);
            let expected = if file[details] == 1 {
                u64_at(file, details + 8) * i as u64
            } else {
                u64_at(file, details + 8 + 8 * i)
            };
            assert_eq!(expected, offset);
            offset += u64_at(file, block + 8) - 24;
            blocks.push(block);
        }
        list = u64_at(file, list + 24) as usize;
    }
    blocks
}

/// Data group addresses, record counts and whole records in the file.
fn groups(file: &[u8]) -> Vec<(usize, u64, u64)> {
    let mut groups = Vec::new();
    let mut dg = u64_at(file, 64 + 24) as usize;
    while dg != 0 {
        let cg = u64_at(file, dg + 32) as usize;
        let size = u64::from(u32::from_le_bytes(file[cg + 96..cg + 100].try_into().unwrap()));
        let bytes: u64 = (data_blocks(file, dg + 40, b"##DT").iter())
            .map(|&block| u64_at(file, block + 8) - 24)
            .sum();
        check_text(file, dg, cg, size as usize);
        groups.push((dg, u64_at(file, cg + 80), bytes.checked_div(size).unwrap_or(0)));
        dg = u64_at(file, dg + 24) as usize;
    }
    groups
}

/// The bytes in the blocks of [`data_blocks`].
fn contents<'a>(file: &'a [u8], link: usize, id: &[u8]) -> Vec<&'a [u8]> {
    (data_blocks(file, link, id).iter())
        .map(|&at| &file[at + 24..at + u64_at(file, at + 8) as usize])
        .collect()
}

/// Check that every record leads to a whole value of each variable-length
/// channel, and return the sizes of the `##SD` blocks per channel.
fn check_text(file: &[u8], dg: usize, cg: usize, size: usize) -> Vec<Vec<usize>> {
    let mut sizes = Vec::new();
    let mut cn = u64_at(file, cg + 32) as usize;
    while cn != 0 {
        if file[cn + 88] == 1 {
            let blocks = contents(file, cn + 64, b"##SD");
            // Where a value starts in the stream.
            let (mut starts, mut stream) = (std::collections::HashSet::new(), 0);
            for block in &blocks {
                let mut at = 0;
                while at < block.len() {
                    starts.insert((stream + at) as u64);
                    at += 4 + u32::from_le_bytes(block[at..at + 4].try_into().unwrap()) as usize;
                }
                assert_eq!(at, block.len(), "a value is cut");
                stream += at;
            }
            sizes.push(blocks.iter().map(|block| block.len()).collect());
            let offset = u32::from_le_bytes(file[cn + 92..cn + 96].try_into().unwrap()) as usize;
            for records in contents(file, dg + 40, b"##DT") {
                for record in records.chunks(size) {
                    let at = u64_at(record, offset);
                    assert!(starts.contains(&at), "no value at {at} of {stream}");
                }
            }
        }
        cn = u64_at(file, cn + 24) as usize;
    }
    sizes
}

/// The file as a reader sees it that ignores the unfinalized mark. The links
/// are checked too.
fn as_finished(mut file: Vec<u8>) -> Vec<u8> {
    groups(&file);
    file[..8].copy_from_slice(b"MDF     ");
    file[60..64].fill(0);
    file
}

/// The values of channel `v` of each group, equal in both readers. The count
/// in the file may only be behind when `behind` says so.
fn read_groups(file: Vec<u8>, behind: bool) -> Vec<Vec<f64>> {
    let mdf = Mdf::from_bytes(file.clone()).unwrap();
    let index = MdfIndex::from_bytes(file.clone()).unwrap();
    let mut index = index.open(Bytes(file));
    let groups = mdf.groups().unwrap();
    (groups.iter().enumerate())
        .map(|(position, group)| {
            let options = ReadOptions::new().group(position);
            let direct = mdf.values("v", &options).unwrap();
            assert_eq!(index.values("v", &options).unwrap(), direct);
            let count = direct.len() as u64;
            assert!(group.record_count == count || behind && group.record_count < count);
            direct
        })
        .collect()
}

/// What a reader finds in the file being written at `path`.
fn live(path: &str) -> Vec<Vec<f64>> {
    let file = std::fs::read(path).unwrap();
    assert!(is_marked(&file));
    assert!(Mdf::from_file(path).is_err() && MdfIndex::from_file(path).is_err());
    read_groups(as_finished(file), false)
}

/// What a reader finds in the finished file at `path`.
fn finished(path: &str) -> Vec<Vec<f64>> {
    let file = std::fs::read(path).unwrap();
    assert!(!is_marked(&file));
    read_groups(file, false)
}

struct Bytes(Vec<u8>);

impl ByteRangeReader for Bytes {
    type Error = MdfError;

    fn read_range(&mut self, offset: u64, length: u64) -> Result<Vec<u8>, MdfError> {
        Ok(self.0[offset as usize..(offset + length) as usize].to_vec())
    }
}

fn count_up(count: usize) -> Vec<f64> {
    (0..count).map(|i| i as f64).collect()
}

/// Start `count` groups whose records are a float `v` and `padding` bytes.
fn start(w: &mut MdfWriter, count: usize, padding: u32) -> Vec<String> {
    w.init_mdf_file().unwrap();
    let mut ids = Vec::new();
    for _ in 0..count {
        let g = w.add_channel_group(None).unwrap();
        let v = w.add_float_channel(&g, "v").unwrap();
        if padding > 0 {
            w.add_channel_with(&g, Some(&v), |c| {
                c.name = Some("padding".into());
                c.data_type = DataType::ByteArray;
                c.bit_count = padding * 8;
            })
            .unwrap();
        }
        ids.push(g);
    }
    for g in &ids {
        w.start_data_block(g).unwrap();
    }
    ids
}

fn record(i: usize, padding: u32) -> Vec<DecodedValue> {
    let mut record = vec![float(i as f64)];
    if padding > 0 {
        record.push(DecodedValue::ByteArray(vec![i as u8; padding as usize]));
    }
    record
}

fn write(w: &mut MdfWriter, group: &str, range: std::ops::Range<usize>, padding: u32) {
    for i in range {
        w.write_record(group, &record(i, padding)).unwrap();
    }
}

#[test]
fn full_blocks_are_readable_without_a_flush() {
    let path = tmp("full_blocks.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    let g = start(&mut w, 1, 1016).remove(0);
    w.flush(false).unwrap();
    let per_block = (BLOCK - 24) / 1024;
    for blocks in 0..4 {
        let full = blocks * per_block;
        // The first record behind a full block publishes the block.
        write(&mut w, &g, full..full + 1, 1016);
        assert_eq!(live(&path), [count_up(full)]);
        write(&mut w, &g, full + 1..full + per_block, 1016);
        assert_eq!(live(&path), [count_up(full)]);
    }
    w.finalize().unwrap();
    assert_eq!(finished(&path), [count_up(4 * per_block)]);
}

#[test]
fn a_flush_at_a_block_boundary_shows_the_full_block() {
    let path = tmp("boundary.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    let g = start(&mut w, 1, 0).remove(0);
    let per_block = (BLOCK - 24) / 8;
    let values = count_up(2 * per_block + 1);
    for (from, to) in [
        (0, per_block - 1),
        (per_block - 1, per_block),
        (per_block, per_block + 1),
        (per_block + 1, 2 * per_block),
        (2 * per_block, 2 * per_block + 1),
    ] {
        w.write_columns(&g, &[ColumnData::F64(&values[from..to])]).unwrap();
        w.flush(false).unwrap();
        assert_eq!(live(&path), [&values[..to]]);
    }
    w.finalize().unwrap();
    assert_eq!(finished(&path), [values]);
}

#[test]
fn a_flush_shows_every_record_and_needs_no_new_blocks_for_one_group() {
    let path = tmp("flush.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    // Nothing to write yet.
    w.flush(false).unwrap();
    let g = start(&mut w, 1, 0).remove(0);
    w.flush(true).unwrap();
    assert_eq!(live(&path), [count_up(0)]);
    let start = w.offset();
    for i in 0..50 {
        write(&mut w, &g, i..i + 1, 0);
        w.flush(i % 10 == 0).unwrap();
        assert_eq!(live(&path), [count_up(i + 1)]);
        w.flush(false).unwrap();
    }
    assert_eq!(w.offset(), start + 50 * 8);
    w.finalize().unwrap();
    assert_eq!(finished(&path), [count_up(50)]);
}

#[test]
fn alternating_groups_are_readable_after_a_flush() {
    let path = tmp("alternating.mf4");
    // Patches of bytes in the buffer, in the file, and always in the file.
    for capacity in [1 << 20, 100, 0] {
        let mut w = MdfWriter::new_with_capacity(&path, capacity).unwrap();
        let ids = start(&mut w, 3, 0);
        let mut counts = [0; 3];
        for step in 0..120 {
            // Runs of one group, and all three in turn.
            let group = if step % 40 < 20 { step % 3 } else { step / 40 };
            let rows = 1 + step % 4;
            write(&mut w, &ids[group], counts[group]..counts[group] + rows, 0);
            counts[group] += rows;
            // Whatever is in the file now must hold together.
            let now = std::fs::read(&path).unwrap();
            if now.len() > 1000 {
                for (_, count, records) in groups(&now) {
                    assert!(count <= records);
                }
            }
            if step % 7 == 0 || step % 40 > 30 {
                w.flush(false).unwrap();
                assert_eq!(live(&path), counts.map(count_up));
            }
        }
        w.finish_data_block(&ids[1]).unwrap();
        write(&mut w, &ids[0], counts[0]..counts[0] + 1, 0);
        counts[0] += 1;
        w.flush(false).unwrap();
        assert_eq!(live(&path), counts.map(count_up));
        w.finalize().unwrap();
        assert_eq!(finished(&path), counts.map(count_up));
    }
}

/// Once a group is on its own again, flushing appends nothing but records.
#[test]
fn a_group_alone_again_continues_in_one_block() {
    let path = tmp("alone_again.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    let ids = start(&mut w, 2, 0);
    write(&mut w, &ids[0], 0..1, 0);
    write(&mut w, &ids[1], 0..1, 0);
    write(&mut w, &ids[0], 1..2, 0);
    w.flush(false).unwrap();
    write(&mut w, &ids[0], 2..3, 0);
    w.flush(false).unwrap();
    let before = w.offset();
    for i in 3..30 {
        write(&mut w, &ids[0], i..i + 1, 0);
        w.flush(false).unwrap();
        assert_eq!(live(&path), [count_up(i + 1), count_up(1)]);
    }
    assert_eq!(w.offset(), before + 27 * 8);
}

/// Tiny blocks never fill up: 4 MB of them are published together.
#[test]
fn groups_that_alternate_record_by_record_are_published_too() {
    let path = tmp("alternating_records.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    let ids = start(&mut w, 2, 1000);
    let rows = 2 * BLOCK / 1008;
    for i in 0..rows {
        write(&mut w, &ids[0], i..i + 1, 1000);
        write(&mut w, &ids[1], i..i + 1, 1000);
    }
    let seen = live(&path);
    for values in &seen {
        assert_eq!(values, &count_up(values.len()));
        assert!((values.len()..values.len() + BLOCK / 1008 + 1).contains(&rows));
    }
    // Two or three publishings, not one list per block.
    let file = std::fs::read(&path).unwrap();
    let lists = file.windows(4).filter(|w| w == b"##DL").count();
    assert!((2..=10).contains(&lists), "{lists} lists");
    w.flush(false).unwrap();
    assert_eq!(live(&path), [count_up(rows), count_up(rows)]);
    w.finalize().unwrap();
    assert_eq!(finished(&path), [count_up(rows), count_up(rows)]);
}

#[test]
fn an_interval_of_zero_flushes_at_every_write_call() {
    let path = tmp("interval.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    w.set_flush_interval(Some(0.0), false).unwrap();
    w.init_mdf_file().unwrap();
    let floats = w.add_channel_group(None).unwrap();
    w.add_float_channel(&floats, "v").unwrap();
    let ints = w.add_channel_group(None).unwrap();
    w.add_int_channel(&ints, "v").unwrap();
    let raw = w.add_channel_group(None).unwrap();
    w.add_float_channel(&raw, "v").unwrap();
    w.start_data_block(&floats).unwrap();
    w.start_data_block(&ints).unwrap();
    w.start_data_block_for_cg_raw(&raw, 0, 8, 0).unwrap();
    let mut counts = [0; 3];
    let mut check = |group: usize, rows: usize| {
        counts[group] += rows;
        assert_eq!(live(&path), counts.map(count_up));
    };
    w.write_record(&floats, &[float(0.0)]).unwrap();
    check(0, 1);
    w.write_record_u64(&ints, &[0]).unwrap();
    check(1, 1);
    w.write_raw_record(&raw, &0f64.to_le_bytes()).unwrap();
    check(2, 1);
    w.write_records(&floats, [&[float(1.0)][..], &[float(2.0)]]).unwrap();
    check(0, 2);
    w.write_records_f64(&floats, [&[3.0][..]]).unwrap();
    check(0, 1);
    w.write_columns_f64(&floats, &[&[4.0, 5.0]]).unwrap();
    check(0, 2);
    w.write_records_u64(&ints, [&[1u64][..], &[2]]).unwrap();
    check(1, 2);
    w.write_columns(&ints, &[ColumnData::U64(&[3])]).unwrap();
    check(1, 1);
    // The records before a refused one.
    w.write_records(&floats, [&[float(6.0)][..], &[DecodedValue::ByteArray(vec![])]])
        .unwrap_err();
    check(0, 1);

    w.set_flush_interval(None, false).unwrap();
    w.write_record_u64(&ints, &[4]).unwrap();
    check(1, 0);
    w.set_flush_interval(Some(3600.0), true).unwrap();
    w.write_record_u64(&ints, &[5]).unwrap();
    check(1, 0);
    w.finalize().unwrap();
    assert_eq!(finished(&path), [count_up(7), count_up(6), count_up(1)]);
}

#[test]
fn an_interval_that_is_no_time_is_refused() {
    let mut w = MdfWriter::new(&tmp("bad_interval.mf4")).unwrap();
    for seconds in [f64::NAN, -1.0, f64::INFINITY, f64::NEG_INFINITY, 1e300] {
        let result = w.set_flush_interval(Some(seconds), false);
        assert!(matches!(result, Err(MdfError::InvalidArgument(_))), "{seconds}");
    }
}

#[test]
fn records_without_bytes_are_counted() {
    let path = tmp("no_bytes.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    w.init_mdf_file().unwrap();
    let g = w.add_channel_group(None).unwrap();
    w.add_channel_with(&g, None, |c| {
        c.name = Some("v".into());
        c.channel_type = 3; // virtual master: the record number
        c.sync_type = 1;
        c.data_type = DataType::UnsignedIntegerLE;
    })
    .unwrap();
    w.start_data_block_for_cg_raw(&g, 0, 0, 0).unwrap();
    for i in 0..5 {
        w.write_raw_record(&g, &[]).unwrap();
        w.flush(false).unwrap();
        assert_eq!(groups(&std::fs::read(&path).unwrap())[0].1, i + 1);
    }
    w.set_flush_interval(Some(0.0), false).unwrap();
    w.write_raw_record(&g, &[]).unwrap();
    assert_eq!(groups(&std::fs::read(&path).unwrap())[0].1, 6);
    w.finalize().unwrap();
    assert_eq!(groups(&std::fs::read(&path).unwrap())[0].1, 6);
}

/// What the file refers to stays right while more groups are added.
#[test]
fn groups_can_be_added_after_a_flush() {
    let path = tmp("added_later.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    let g = start(&mut w, 1, 0).remove(0);
    write(&mut w, &g, 0..3, 0);
    w.flush(false).unwrap();
    let other = w.add_channel_group(None).unwrap();
    assert_eq!(groups(&std::fs::read(&path).unwrap())[0].1, 3);
    w.add_float_channel(&other, "v").unwrap();
    assert_eq!(live(&path)[0], count_up(3));
    w.start_data_block(&other).unwrap();
    write(&mut w, &other, 0..2, 0);
    write(&mut w, &g, 3..5, 0);
    w.flush(false).unwrap();
    assert_eq!(live(&path), [count_up(5), count_up(2)]);
    w.finalize().unwrap();
    assert_eq!(finished(&path), [count_up(5), count_up(2)]);
}

#[test]
fn a_dropped_writer_leaves_the_mark() {
    let path = tmp("dropped.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    let g = start(&mut w, 1, 0).remove(0);
    write(&mut w, &g, 0..3, 0);
    w.flush(false).unwrap();
    write(&mut w, &g, 3..5, 0);
    drop(w);
    assert_eq!(live(&path), [count_up(3)]);

    let mut w = MdfWriter::new(&path).unwrap();
    let g = start(&mut w, 1, 0).remove(0);
    write(&mut w, &g, 0..3, 0);
    w.finish_data_block(&g).unwrap();
    drop(w);
    assert_eq!(live(&path), [count_up(3)]);
}

#[test]
fn a_mapped_file_is_live() {
    let path = tmp("mapped_live.mf4");
    let mut w = MdfWriter::new_mmap(&path, 3 * BLOCK).unwrap();
    let ids = start(&mut w, 2, 1000);
    write(&mut w, &ids[0], 0..10, 1000);
    write(&mut w, &ids[1], 0..5, 1000);
    w.flush(true).unwrap();
    assert_eq!(live(&path), [count_up(10), count_up(5)]);
    let per_block = (BLOCK - 24) / 1008;
    write(&mut w, &ids[1], 5..per_block + 1, 1000);
    assert_eq!(live(&path), [count_up(10), count_up(per_block)]);
    w.finalize().unwrap();
    assert_eq!(finished(&path), [count_up(10), count_up(per_block + 1)]);
}

/// A full mapped file cannot be finished, only read up to there.
#[test]
fn a_finalize_that_fails_leaves_the_mark() {
    let path = tmp("finalize_fails.mf4");
    for finish_first in [false, true] {
        let mut w = MdfWriter::new_mmap(&path, 4096).unwrap();
        let ids = start(&mut w, 2, 0);
        // Two blocks of a group need a list: there is no room for it.
        write(&mut w, &ids[0], 0..1, 0);
        write(&mut w, &ids[1], 0..1, 0);
        write(&mut w, &ids[0], 1..2, 0);
        while w.write_record(&ids[0], &[float(2.0)]).is_ok() {}
        if finish_first {
            w.finish_data_block(&ids[0]).unwrap_err();
            w.write_record(&ids[0], &[float(2.0)]).unwrap_err();
        }
        w.finalize().unwrap_err();
        assert_eq!(live(&path), [count_up(1), count_up(1)]);
    }
}

/// A file in memory that others can look at, whose writes start to fail.
#[derive(Clone, Default)]
struct Shared(Rc<RefCell<State>>);

#[derive(Default)]
struct State {
    file: Cursor<Vec<u8>>,
    /// Operations so far, and the ones that fail.
    done: usize,
    failing: std::ops::Range<usize>,
    /// Check the file after every operation, once it has two groups.
    check: bool,
}

impl Shared {
    fn failing(failing: std::ops::Range<usize>) -> Self {
        let shared = Shared::default();
        shared.0.borrow_mut().failing = failing;
        shared
    }

    fn bytes(&self) -> Vec<u8> {
        self.0.borrow().file.get_ref().clone()
    }
}

impl State {
    fn run<T>(&mut self, work: impl FnOnce(&mut Cursor<Vec<u8>>, bool) -> std::io::Result<T>) -> std::io::Result<T> {
        self.done += 1;
        let fails = self.failing.contains(&(self.done - 1));
        let result = work(&mut self.file, fails);
        if self.check {
            for (_, count, records) in groups(self.file.get_ref()) {
                assert!(count <= records);
            }
        }
        result
    }
}

impl Write for Shared {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().run(|file, fails| {
            if !fails {
                return file.write(data);
            }
            // As a full disk: some of the bytes, but no broken 8-byte patch.
            if data.len() > 64 {
                file.write_all(&data[..data.len() / 2])?;
            }
            Err(std::io::Error::other("the test disk is full"))
        })
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.borrow_mut().run(|_, fails| match fails {
            true => Err(std::io::Error::other("the test disk is full")),
            false => Ok(()),
        })
    }
}

impl Seek for Shared {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.0.borrow_mut().file.seek(to)
    }
}

/// Four records fill a block.
const LARGE: u32 = 1_000_000;

/// Write two groups with full blocks, alternation and flushes. Returns how many
/// records were accepted per group; a record that fails is not tried again.
fn write_story(w: &mut MdfWriter, ids: &[String]) -> [Vec<f64>; 2] {
    let mut accepted = [Vec::new(), Vec::new()];
    for step in 0..14 {
        let group = usize::from(matches!(step, 5 | 7 | 8 | 12));
        if w.write_record(&ids[group], &record(step, LARGE)).is_ok() {
            accepted[group].push(step as f64);
        }
        if matches!(step, 2 | 6 | 7 | 9) {
            let _ = w.flush(false);
        }
    }
    accepted
}

#[test]
fn a_writer_in_memory_is_consistent_after_every_operation() {
    let shared = Shared::default();
    let mut w = MdfWriter::new_from_writer(shared.clone());
    let ids = start(&mut w, 2, LARGE);
    shared.0.borrow_mut().check = true;
    let accepted = write_story(&mut w, &ids);
    w.flush(true).unwrap();
    assert!(is_marked(&shared.bytes()));
    assert_eq!(read_groups(as_finished(shared.bytes()), false), accepted);
    w.finalize().unwrap();
    assert!(!is_marked(&shared.bytes()));
    assert_eq!(read_groups(shared.bytes(), false), accepted);
}

/// Every operation fails once, alone or with all after it.
#[test]
fn records_before_an_error_stay_readable() {
    let probe = Shared::default();
    let mut w = MdfWriter::new_from_writer(probe.clone());
    let ids = start(&mut w, 2, LARGE);
    let first = probe.0.borrow().done;
    write_story(&mut w, &ids);
    w.finalize().unwrap();
    let last = probe.0.borrow().done;
    assert!(last - first > 40, "{first}..{last}");

    for n in first..last {
        for end in [n + 1, usize::MAX] {
            let shared = Shared::failing(n..end);
            let mut w = MdfWriter::new_from_writer(shared.clone());
            let ids = start(&mut w, 2, LARGE);
            shared.0.borrow_mut().check = true;
            let accepted = write_story(&mut w, &ids);
            let before = shared.bytes();
            let finalized = w.finalize();
            let file = shared.bytes();
            // The last operation flushes the writer with the complete file.
            assert_eq!(is_marked(&file), finalized.is_err() && n < last - 1, "operation {n}");
            let read = read_groups(as_finished(file), finalized.is_err());
            if finalized.is_ok() {
                assert_eq!(read, accepted, "operation {n}");
            }
            for (read, accepted) in read.iter().zip(&accepted) {
                assert_eq!(read, &accepted[..read.len()], "operation {n}");
            }
            // At least what the last flush or full block before the error left.
            if end == usize::MAX {
                let published = |file: &[u8]| groups(file).iter().map(|g| g.1).collect::<Vec<_>>();
                let (before, after) = (published(&before), published(&shared.bytes()));
                assert!(before.iter().zip(&after).all(|(before, after)| before <= after));
            }
        }
    }
}

/// A group with a float `v`, a text `s` and bytes `b`.
fn text_group(w: &mut MdfWriter) -> String {
    let g = w.add_channel_group(None).unwrap();
    w.add_float_channel(&g, "v").unwrap();
    w.add_string_channel(&g, "s").unwrap();
    w.add_channel(&g, "b", DataType::ByteArray).unwrap();
    g
}

/// Texts of very different lengths, some of them empty.
fn text(i: usize) -> String {
    let length = [0, 1, 3, 40, 1000][i % 5];
    format!("{i:0length$}").chars().take(length).collect()
}

fn text_record(i: usize) -> [DecodedValue; 3] {
    [
        float(i as f64),
        DecodedValue::String(text(i)),
        DecodedValue::ByteArray(text(i * 7 + 1).into_bytes()),
    ]
}

/// Both readers find exactly the first `counts` records of [`text_record`].
fn check_text_records(file: Vec<u8>, counts: &[usize]) {
    let mdf = Mdf::from_bytes(file.clone()).unwrap();
    let index = MdfIndex::from_bytes(file.clone()).unwrap();
    let mut index = index.open(Bytes(file));
    for (group, &count) in counts.iter().enumerate() {
        assert_eq!(mdf.groups().unwrap()[group].record_count, count as u64);
        let options = ReadOptions::new().group(group);
        for (position, channel) in ["v", "s", "b"].into_iter().enumerate() {
            let expected: Vec<_> = (0..count).map(|i| Some(text_record(i)[position].clone())).collect();
            assert!(mdf.read(channel, &options).unwrap().values == expected, "{channel}");
            assert!(index.read(channel, &options).unwrap().values == expected, "{channel}");
        }
    }
}

fn live_file(path: &str) -> Vec<u8> {
    let file = std::fs::read(path).unwrap();
    assert!(is_marked(&file));
    as_finished(file)
}

#[test]
fn text_is_readable_after_every_flush() {
    let path = tmp("text_flush.mf4");
    for capacity in [1 << 20, 100, 0] {
        let mut w = MdfWriter::new_with_capacity(&path, capacity).unwrap();
        w.init_mdf_file().unwrap();
        let ids = [0; 3].map(|_| text_group(&mut w));
        ids.iter().for_each(|g| w.start_data_block(g).unwrap());
        w.flush(false).unwrap();
        // The last group stays without records.
        check_text_records(live_file(&path), &[0, 0, 0]);
        let mut counts = [0; 3];
        for step in 0..60 {
            let group = if step < 30 { step % 2 } else { 0 };
            w.write_record(&ids[group], &text_record(counts[group])).unwrap();
            counts[group] += 1;
            let refused = [float(0.0), DecodedValue::String("lost".into()), float(1.0)];
            if step % 3 == 0 {
                w.write_record(&ids[group], &refused).unwrap_err();
            }
            if step < 20 || step % 7 == 0 {
                w.flush(false).unwrap();
                check_text_records(live_file(&path), &counts);
                // Right after a write-out.
                w.write_record(&ids[1 - group], &refused).unwrap_err();
            }
        }
        let batch: Vec<_> = (counts[1]..counts[1] + 20).map(text_record).collect();
        w.write_records(&ids[1], batch.iter().map(|r| &r[..])).unwrap();
        counts[1] += 20;
        w.finish_data_block(&ids[0]).unwrap();
        w.flush(false).unwrap();
        check_text_records(live_file(&path), &counts);
        w.finalize().unwrap();
        check_text_records(std::fs::read(&path).unwrap(), &counts);
    }
}

#[test]
fn an_interval_publishes_text_too() {
    let path = tmp("text_interval.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    w.init_mdf_file().unwrap();
    let g = text_group(&mut w);
    w.start_data_block(&g).unwrap();
    w.set_flush_interval(Some(0.0), false).unwrap();
    for i in 0..20 {
        w.write_record(&g, &text_record(i)).unwrap();
        check_text_records(live_file(&path), &[i + 1]);
    }
    // Dropped: what is there stays, and stays marked.
    drop(w);
    check_text_records(live_file(&path), &[20]);
}

/// Much text fills blocks long before the records do.
#[test]
fn text_makes_blocks_of_4_mb() {
    let path = tmp("text_heavy.mf4");
    // One record at a time, and all in one batch.
    for batch in [false, true] {
        let mut w = MdfWriter::new(&path).unwrap();
        w.init_mdf_file().unwrap();
        let g = text_group(&mut w);
        w.start_data_block(&g).unwrap();
        let record = |i: usize| {
            let text = DecodedValue::String(format!("{i:01000}"));
            [float(i as f64), text, DecodedValue::ByteArray(vec![i as u8; 100])]
        };
        let rows = 15_000;
        if batch {
            let records: Vec<_> = (0..rows).map(record).collect();
            w.write_records(&g, records.iter().map(|r| &r[..])).unwrap();
        } else {
            (0..rows).for_each(|i| w.write_record(&g, &record(i)).unwrap());
        }
        let blocks = |file: &[u8]| {
            let (dg, _, records) = groups(file)[0];
            let text = check_text(file, dg, u64_at(file, dg + 32) as usize, 24);
            let data = data_blocks(file, dg + 40, b"##DT").len();
            (records as usize, data, text)
        };
        let check = |file: &[u8], records: usize| {
            let mdf = Mdf::from_bytes(file.to_vec()).unwrap();
            assert_eq!(mdf.values("v", None).unwrap(), count_up(records));
            let texts = mdf.read("s", None).unwrap().values;
            assert!(texts.iter().enumerate().all(|(i, t)| *t == Some(record(i)[1].clone())));
        };
        // At most 4 MB of text were pending: 1108 bytes per record.
        let file = live_file(&path);
        let (seen, data, sizes) = blocks(&file);
        assert!(seen < rows && seen + BLOCK / 1108 >= rows, "{seen} of {rows}");
        assert_eq!(data, 4);
        assert_eq!([sizes[0].len(), sizes[1].len()], [3, 3]);
        check(&file, seen);
        w.finalize().unwrap();
        let file = std::fs::read(&path).unwrap();
        let (seen, data, sizes) = blocks(&file);
        assert_eq!((seen, data), (rows, 4));
        assert_eq!([sizes[0].len(), sizes[1].len()], [4, 4]);
        assert!(sizes.concat().iter().all(|&size| size <= BLOCK));
        check(&file, rows);
    }
}

#[test]
fn values_around_the_block_size_and_larger() {
    let path = tmp("large_values.mf4");
    let limit = BLOCK - 24 - 4;
    let sizes = [
        0,
        limit,
        0,
        limit - 1,
        1,
        limit + 1,
        3,
        2 * BLOCK,
        2 * BLOCK,
        10,
        limit - 4,
        0,
        5,
    ];
    let value = |i: usize| DecodedValue::ByteArray(vec![i as u8; sizes[i]]);
    for flush in [false, true] {
        let mut w = MdfWriter::new(&path).unwrap();
        w.init_mdf_file().unwrap();
        let g = w.add_channel_group(None).unwrap();
        w.add_channel(&g, "b", DataType::ByteArray).unwrap();
        w.add_channel(&g, "c", DataType::ByteArray).unwrap();
        w.start_data_block(&g).unwrap();
        for i in 0..sizes.len() {
            w.write_record(&g, &[value(i), value(sizes.len() - 1 - i)]).unwrap();
            if flush {
                w.flush(false).unwrap();
                let mdf = Mdf::from_bytes(live_file(&path)).unwrap();
                let expected: Vec<_> = (0..=i).map(|i| Some(value(i))).collect();
                assert!(mdf.read("b", None).unwrap().values == expected);
            }
        }
        w.finalize().unwrap();
        let file = std::fs::read(&path).unwrap();
        let (dg, count, records) = groups(&file)[0];
        assert_eq!((count, records), (sizes.len() as u64, sizes.len() as u64));
        for blocks in check_text(&file, dg, u64_at(&file, dg + 32) as usize, 16) {
            // A larger block holds one value.
            assert!(
                blocks.iter().all(|&b| b <= BLOCK - 24 || sizes.contains(&(b - 4))),
                "{blocks:?}"
            );
        }
        let (mdf, index) = (Mdf::from_bytes(file).unwrap(), MdfIndex::from_file(&path).unwrap());
        for (channel, reverse) in [("b", false), ("c", true)] {
            let row = |i: usize| if reverse { sizes.len() - 1 - i } else { i };
            let expected: Vec<_> = (0..sizes.len()).map(|i| Some(value(row(i)))).collect();
            assert!(mdf.read(channel, None).unwrap().values == expected);
            assert!(index.read(channel, None).unwrap().values == expected);
        }
    }
}

/// Values and records that the caller lays out.
#[test]
fn raw_signal_data_is_live() {
    let path = tmp("raw_signal.mf4");
    for finish_records_first in [false, true] {
        let mut w = MdfWriter::new(&path).unwrap();
        w.init_mdf_file().unwrap();
        let g = w.add_channel_group(None).unwrap();
        w.add_float_channel(&g, "v").unwrap();
        let s = w.add_string_channel(&g, "s").unwrap();
        w.start_data_block_for_cg_raw(&g, 0, 16, 0).unwrap();
        w.start_signal_data_block(&s).unwrap();
        w.start_signal_data_block(&s).unwrap_err();
        let value = |i: usize| format!("{i},").repeat(70_000 + i);
        let check = |file: Vec<u8>, count: usize| {
            let mdf = Mdf::from_bytes(file).unwrap();
            assert_eq!(mdf.values("v", None).unwrap(), count_up(count));
            let expected: Vec<_> = (0..count).map(|i| Some(DecodedValue::String(value(i)))).collect();
            assert!(mdf.read("s", None).unwrap().values == expected);
        };
        let mut offset = 0u64;
        for i in 0..60 {
            w.write_signal_data(&s, value(i).as_bytes()).unwrap();
            let record = [(i as f64).to_le_bytes(), offset.to_le_bytes()].concat();
            w.write_raw_record(&g, &record).unwrap();
            offset += 4 + value(i).len() as u64;
            if i % 13 == 0 {
                w.flush(false).unwrap();
                check(live_file(&path), i + 1);
            }
        }
        if finish_records_first {
            w.finish_data_block(&g).unwrap();
            check(live_file(&path), 60);
            w.finish_signal_data_block(&s).unwrap();
        } else {
            w.finish_signal_data_block(&s).unwrap();
            w.finish_data_block(&g).unwrap();
        }
        check(live_file(&path), 60);
        w.finalize().unwrap();
        check(std::fs::read(&path).unwrap(), 60);
    }
}

/// [`records_before_an_error_stay_readable`] for text, which fills the blocks.
#[test]
fn text_before_an_error_stays_readable() {
    let large = |i: usize| DecodedValue::String(format!("{i:02}").repeat(500_000));
    let story = |shared: &Shared| {
        let mut w = MdfWriter::new_from_writer(shared.clone());
        w.init_mdf_file().unwrap();
        let ids = [0; 2].map(|_| text_group(&mut w));
        ids.iter().for_each(|g| w.start_data_block(g).unwrap());
        let start = shared.0.borrow().done;
        shared.0.borrow_mut().check = true;
        let mut accepted = [Vec::new(), Vec::new()];
        for i in 0..14 {
            let group = usize::from(i % 5 == 2 || i == 8);
            let bytes = DecodedValue::ByteArray(vec![i as u8; i]);
            let record = [float(i as f64), large(i), bytes];
            let written = if i % 4 == 3 {
                w.write_records(&ids[group], [&record[..]])
            } else {
                w.write_record(&ids[group], &record)
            };
            if written.is_ok() {
                accepted[group].push(i);
            }
            if i == 6 || i == 8 {
                let _ = w.flush(false);
            }
        }
        (start, accepted, w.finalize().is_ok())
    };
    let probe = Shared::default();
    let (first, _, finalized) = story(&probe);
    let last = probe.0.borrow().done;
    assert!(finalized && last - first > 50, "{first}..{last}");
    for n in first..last {
        for end in [n + 1, usize::MAX] {
            let shared = Shared::failing(n..end);
            let (_, accepted, finalized) = story(&shared);
            let file = shared.bytes();
            assert_eq!(is_marked(&file), !finalized && n < last - 1, "operation {n}");
            let mdf = Mdf::from_bytes(as_finished(file)).unwrap();
            for (group, accepted) in accepted.iter().enumerate() {
                let options = ReadOptions::new().group(group);
                let texts = mdf.read("s", &options).unwrap().values;
                let bytes = mdf.read("b", &options).unwrap().values;
                assert!(texts.len() <= accepted.len() && (!finalized || texts.len() == accepted.len()));
                for ((text, bytes), &i) in texts.iter().zip(&bytes).zip(accepted) {
                    assert!(*text == Some(large(i)), "operation {n}: text of record {i}");
                    assert!(*bytes == Some(DecodedValue::ByteArray(vec![i as u8; i])));
                }
            }
        }
    }
}
