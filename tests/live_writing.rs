//! A file must show its records while it is being written, never refer to bytes
//! that are not there, and be marked as unfinalized until it is complete.

mod common;

use common::*;
use mf4_rs::blocks::common::DataType;
use mf4_rs::error::MdfError;
use mf4_rs::{ColumnData, DecodedValue, Mdf, MdfIndex, MdfWriter, ReadOptions};

/// Run each scenario with a file, and with a check of all blocks after every
/// operation.
macro_rules! scenarios {
    ($($name:ident)*) => {
        mod scenarios {
            $(#[test]
            fn $name() {
                super::$name(super::on_disk);
                super::$name(super::walked);
            })*
        }
    };
}

scenarios! {
    full_blocks_are_readable_without_a_flush
    a_flush_at_a_block_boundary_shows_the_full_block
    a_flush_shows_every_record_and_needs_no_new_blocks_for_one_group
    alternating_groups_are_readable_after_a_flush
    a_group_alone_again_continues_in_one_block
    groups_that_alternate_record_by_record_are_published_too
    an_interval_of_zero_flushes_at_every_write_call
    records_without_bytes_are_counted
    groups_can_be_added_after_a_flush
    a_dropped_writer_leaves_the_mark
    text_is_readable_after_every_flush
    an_interval_publishes_text_too
    text_makes_blocks_of_4_mb
    values_around_the_block_size_and_larger
    raw_signal_data_is_live
}

fn full_blocks_are_readable_without_a_flush(new: Open) {
    let path = tmp("full_blocks.mf4");
    let mut w = new(&path, 1 << 20);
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

fn a_flush_at_a_block_boundary_shows_the_full_block(new: Open) {
    let path = tmp("boundary.mf4");
    let mut w = new(&path, 1 << 20);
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

fn a_flush_shows_every_record_and_needs_no_new_blocks_for_one_group(new: Open) {
    let path = tmp("flush.mf4");
    let mut w = new(&path, 1 << 20);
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

fn alternating_groups_are_readable_after_a_flush(new: Open) {
    let path = tmp("alternating.mf4");
    // Patches of bytes in the buffer, in the file, and always in the file.
    for capacity in [1 << 20, 100, 0] {
        let mut w = new(&path, capacity);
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
fn a_group_alone_again_continues_in_one_block(new: Open) {
    let path = tmp("alone_again.mf4");
    let mut w = new(&path, 1 << 20);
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
fn groups_that_alternate_record_by_record_are_published_too(new: Open) {
    let path = tmp("alternating_records.mf4");
    let mut w = new(&path, 1 << 20);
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

fn an_interval_of_zero_flushes_at_every_write_call(new: Open) {
    let path = tmp("interval.mf4");
    let mut w = new(&path, 1 << 20);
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

fn records_without_bytes_are_counted(new: Open) {
    let path = tmp("no_bytes.mf4");
    let mut w = new(&path, 1 << 20);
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
fn groups_can_be_added_after_a_flush(new: Open) {
    let path = tmp("added_later.mf4");
    let mut w = new(&path, 1 << 20);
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

fn a_dropped_writer_leaves_the_mark(new: Open) {
    let path = tmp("dropped.mf4");
    let mut w = new(&path, 1 << 20);
    let g = start(&mut w, 1, 0).remove(0);
    write(&mut w, &g, 0..3, 0);
    w.flush(false).unwrap();
    write(&mut w, &g, 3..5, 0);
    drop(w);
    assert_eq!(live(&path), [count_up(3)]);

    let mut w = new(&path, 1 << 20);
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

fn text_is_readable_after_every_flush(new: Open) {
    let path = tmp("text_flush.mf4");
    for capacity in [1 << 20, 100, 0] {
        let mut w = new(&path, capacity);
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

fn an_interval_publishes_text_too(new: Open) {
    let path = tmp("text_interval.mf4");
    let mut w = new(&path, 1 << 20);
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
fn text_makes_blocks_of_4_mb(new: Open) {
    let path = tmp("text_heavy.mf4");
    // One record at a time, and all in one batch.
    for batch in [false, true] {
        let mut w = new(&path, 1 << 20);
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
        assert_eq!(data, 3);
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

fn values_around_the_block_size_and_larger(new: Open) {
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
        let mut w = new(&path, 1 << 20);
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
fn raw_signal_data_is_live(new: Open) {
    let path = tmp("raw_signal.mf4");
    for finish_records_first in [false, true] {
        let mut w = new(&path, 1 << 20);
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

/// A group of the random recording and what was written to it.
struct Recorded {
    id: String,
    v: String,
    kind: usize,
    signal: Option<String>,
    offset: u64,
    rows: usize,
    open: bool,
}

const KINDS: usize = 4;

/// Record `i` of a group: `v`, and `s` for a group with text.
fn random_text(i: usize) -> String {
    format!("{i}").repeat(i * 7 % 40)
}

fn add_recorded(w: &mut MdfWriter, kind: usize) -> Recorded {
    let id = w.add_channel_group(None).unwrap();
    let v = w.add_float_channel(&id, "v").unwrap();
    let mut signal = None;
    match kind {
        // 13 bytes, so blocks end between two multiples of 8.
        0 => drop(w.add_channel_with(&id, Some(&v), |c| {
            c.name = Some("p".into());
            c.data_type = DataType::ByteArray;
            c.bit_count = 40;
        })),
        1 => {}
        _ => signal = Some(w.add_string_channel(&id, "s").unwrap()),
    }
    if kind == 3 {
        w.start_data_block_for_cg_raw(&id, 0, 16, 0).unwrap();
        w.start_signal_data_block(signal.as_ref().unwrap()).unwrap();
    } else {
        w.start_data_block(&id).unwrap();
    }
    Recorded {
        id,
        v,
        kind,
        signal,
        offset: 0,
        rows: 0,
        open: true,
    }
}

fn record_rows(w: &mut MdfWriter, g: &mut Recorded, count: usize) {
    let rows = g.rows..g.rows + count;
    match g.kind {
        1 if count > 3 => {
            let values: Vec<f64> = rows.map(|i| i as f64).collect();
            w.write_columns(&g.id, &[ColumnData::F64(&values)]).unwrap();
        }
        3 => {
            for i in rows {
                let text = random_text(i);
                w.write_signal_data(g.signal.as_ref().unwrap(), text.as_bytes())
                    .unwrap();
                let record = [(i as f64).to_le_bytes(), g.offset.to_le_bytes()].concat();
                w.write_raw_record(&g.id, &record).unwrap();
                g.offset += 4 + text.len() as u64;
            }
        }
        kind => {
            let record = |i: usize| {
                let mut record = vec![float(i as f64)];
                match kind {
                    0 => record.push(DecodedValue::ByteArray(vec![b'#'; 5])),
                    2 => record.push(DecodedValue::String(random_text(i))),
                    _ => {}
                }
                record
            };
            let records: Vec<_> = rows.map(record).collect();
            if count.is_multiple_of(2) {
                w.write_records(&g.id, records.iter().map(|r| &r[..])).unwrap();
            } else {
                records.iter().for_each(|r| w.write_record(&g.id, r).unwrap());
            }
        }
    }
    g.rows += count;
}

fn check_recorded(file: Vec<u8>, groups: &[Recorded]) {
    let mdf = Mdf::from_bytes(file.clone()).unwrap();
    let index = MdfIndex::from_bytes(file.clone()).unwrap();
    let mut index = index.open(Bytes(file));
    for (position, g) in groups.iter().enumerate() {
        let options = ReadOptions::new().group(position);
        assert_eq!(mdf.values("v", &options).unwrap(), count_up(g.rows));
        assert_eq!(index.values("v", &options).unwrap(), count_up(g.rows));
        assert_eq!(mdf.groups().unwrap()[position].record_count, g.rows as u64);
        if g.signal.is_some() {
            let expected: Vec<_> = (0..g.rows)
                .map(|i| Some(DecodedValue::String(random_text(i))))
                .collect();
            assert!(mdf.read("s", &options).unwrap().values == expected);
            assert!(index.read("s", &options).unwrap().values == expected);
        }
    }
}

/// Calls in random order. `Shared` checks after every operation that the blocks
/// can be followed by their lengths, and that all links and counts hold.
#[test]
fn blocks_can_be_followed_at_any_time() {
    for seed in 0..40u64 {
        let mut state = seed * 7919 + 1;
        let mut random = |below: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize % below
        };
        let shared = Shared::default();
        let mut w = MdfWriter::new_from_writer(shared.clone());
        w.set_compression(seed % 4 == 3).unwrap();
        w.init_mdf_file().unwrap();
        let mut groups: Vec<Recorded> = Vec::new();
        for phase in 0..3 {
            for step in 0..60 {
                if step < 2 || random(25) == 0 {
                    // A group is not whole while it is added.
                    shared.0.borrow_mut().check = false;
                    groups.push(add_recorded(&mut w, random(KINDS)));
                    shared.0.borrow_mut().check = true;
                }
                let open: Vec<usize> = (0..groups.len()).filter(|&g| groups[g].open).collect();
                let Some(&g) = open.get(random(open.len().max(1))) else {
                    continue;
                };
                match random(22) {
                    0..=12 => record_rows(&mut w, &mut groups[g], 1 + random(6)),
                    13..=16 => {
                        w.flush(random(4) == 0).unwrap();
                        check_recorded(as_finished(shared.bytes()), &groups);
                    }
                    17 => match random(3) {
                        0 => w.set_channel_group_comment(&groups[g].id, "in the middle").unwrap(),
                        1 => w.set_channel_unit(&groups[g].v, "V").unwrap(),
                        _ => w
                            .set_channel_group_source(&groups[g].id, "TOOL", "NONE", Some("a tool"), None)
                            .unwrap(),
                    },
                    20 => w.add_linear_conversion(&groups[g].v, 0.0, 1.0).unwrap(),
                    21 => drop(
                        w.add_attachment("b.txt", &vec![b'#'; random(90)], None, None, false)
                            .unwrap(),
                    ),
                    18 => w.set_flush_interval((random(3) == 0).then_some(0.0), false).unwrap(),
                    _ => {
                        let group = &mut groups[g];
                        let signal = group.signal.clone().filter(|_| group.kind == 3);
                        let first = random(2) == 0;
                        if let Some(s) = signal.as_ref().filter(|_| first) {
                            w.finish_signal_data_block(s).unwrap();
                        }
                        w.finish_data_block(&group.id).unwrap();
                        if let Some(s) = signal.as_ref().filter(|_| !first) {
                            w.finish_signal_data_block(s).unwrap();
                        }
                        group.open = false;
                    }
                }
            }
            if phase < 2 {
                for g in groups.iter_mut().filter(|g| g.open) {
                    w.finish_data_block(&g.id).unwrap();
                    if let Some(s) = g.signal.as_ref().filter(|_| g.kind == 3) {
                        w.finish_signal_data_block(s).unwrap();
                    }
                    g.open = false;
                }
                w.add_attachment("a.txt", b"##DT in an attachment", None, None, false)
                    .unwrap();
            }
        }
        w.finalize().unwrap();
        assert!(!is_marked(&shared.bytes()));
        check_recorded(shared.bytes(), &groups);
    }
}

/// `flush` must not claim that the records of a group are readable that could
/// not be finished.
#[test]
fn a_flush_finishes_a_group_that_failed_before() {
    for compress in [false, true] {
        for text in [false, true] {
            // Which operation of `finish_data_block` fails.
            for n in 0.. {
                let shared = Shared::default();
                let mut w = MdfWriter::new_from_writer(shared.clone());
                w.set_compression(compress).unwrap();
                w.init_mdf_file().unwrap();
                let mut g = add_recorded(&mut w, if text { 2 } else { 1 });
                record_rows(&mut w, &mut g, 100);
                {
                    let mut state = shared.0.borrow_mut();
                    state.failing = state.done + n..usize::MAX;
                }
                let failed = w.finish_data_block(&g.id).is_err();
                if !failed {
                    assert!(n > 2);
                    break;
                }
                w.flush(true).unwrap_err();
                shared.0.borrow_mut().failing = 0..0;
                w.flush(true).unwrap();
                check_recorded(as_finished(shared.bytes()), std::slice::from_ref(&g));
                w.finalize().unwrap();
                check_recorded(shared.bytes(), &[g]);
            }
        }
    }
}
