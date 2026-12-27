//! Files written with `set_compression(true)` hold the same data as others, in
//! `##DZ` blocks, and are as readable while they are being written.

mod common;

use common::*;
use mf4_rs::{
    ColumnData, DataType, DecodedValue, Mdf, MdfError, MdfIndex, MdfWriter, ReadOptions, cut_mdf_by_time, merge_files,
    to_column_oriented,
};
use std::time::{Duration, Instant};

fn count(file: &[u8], id: &[u8]) -> usize {
    file.windows(id.len()).filter(|w| *w == id).count()
}

/// The data blocks of each group: how many bytes each holds uncompressed.
fn block_sizes(file: &[u8]) -> Vec<Vec<usize>> {
    (groups(file).iter())
        .map(|&(dg, ..)| data_blocks(file, dg + 40, b"##DT").iter().map(|b| b.1).collect())
        .collect()
}

fn compressing(path: &str) -> MdfWriter {
    let mut w = MdfWriter::new(path).unwrap();
    w.set_compression(true).unwrap();
    w
}

/// Every channel reads the same from both files, with every reader and way of
/// reading.
fn assert_same_data(plain: &str, compressed: &str) {
    let files = [plain, compressed].map(|path| std::fs::read(path).unwrap());
    let mdfs = files.each_ref().map(|file| Mdf::from_bytes(file.clone()).unwrap());
    let local = MdfIndex::from_file(compressed).unwrap();
    let size = files[1].len() as u64;
    let remote = MdfIndex::from_range_reader(&mut Bytes(files[1].clone()), size).unwrap();
    let mut readers = [&local, &remote].map(|index| index.open(Bytes(files[1].clone())));
    let groups = mdfs.each_ref().map(|mdf| mdf.groups().unwrap());
    assert_eq!(groups[0].len(), groups[1].len());
    for (position, (group, other)) in groups[0].iter().zip(&groups[1]).enumerate() {
        assert_eq!(group.record_count, other.record_count);
        let whole = ReadOptions::new().group(position);
        let first = group.record_count / 3;
        let mut all_options = vec![
            whole.clone(),
            whole.clone().records(first, 1000.min(group.record_count - first)),
        ];
        if group.name.is_some() {
            // Has a time channel.
            all_options.push(whole.clone().time(Some(0.5), Some(1.25)));
            all_options.push(whole.clone().time(Some(-2.0), Some(-1.0)));
        }
        let names: Vec<&str> = group.channels.iter().filter_map(|c| c.name.as_deref()).collect();
        for options in &all_options {
            let expected = mdfs[0].read_many(&names, options).unwrap();
            let mut results = vec![mdfs[1].read_many(&names, options).unwrap()];
            for reader in &mut readers {
                results.push(reader.read_many(&names, options).unwrap());
                results.push(names.iter().map(|name| reader.read(name, options).unwrap()).collect());
            }
            for (expected, name) in expected.iter().zip(&names) {
                let single = mdfs[1].read(name, options).unwrap();
                assert!(single.values == expected.values && single.timestamps == expected.timestamps);
            }
            for result in results {
                assert_eq!(result.len(), expected.len());
                for (got, expected) in result.iter().zip(&expected) {
                    assert_eq!(got.name, expected.name);
                    assert!(got.timestamps == expected.timestamps, "{} {options:?}", got.name);
                    assert!(got.values == expected.values, "{} {options:?}", got.name);
                }
            }
        }
    }
}

/// Write the same with and without compression and compare. Returns the paths.
fn same_data(name: &str, write: impl Fn(&mut MdfWriter)) -> [String; 2] {
    let paths = [false, true].map(|compress| {
        let path = tmp(&format!("{name}_{compress}.mf4"));
        let mut w = MdfWriter::new(&path).unwrap();
        w.set_compression(compress).unwrap();
        w.init_mdf_file().unwrap();
        w.set_start_time(1_700_000_000_000_000_000).unwrap();
        write(&mut w);
        w.finalize().unwrap();
        path
    });
    for (path, compressed) in paths.iter().zip([false, true]) {
        let file = std::fs::read(path).unwrap();
        assert!(!is_marked(&file));
        assert_eq!(count(&file, b"##DZ") > 0, compressed);
        for (_, count, records) in groups(&file) {
            assert_eq!(count, records);
        }
    }
    assert_same_data(&paths[0], &paths[1]);
    paths
}

/// A group with channels of every width, and an unused byte between them.
fn mixed_group(w: &mut MdfWriter, name: &str) -> String {
    let g = w.add_channel_group(Some(name)).unwrap();
    w.add_time_channel(&g, "Time").unwrap();
    w.add_float32_channel(&g, "f").unwrap();
    let i = w.add_int_channel(&g, "i").unwrap();
    w.add_linear_conversion(&i, 5.0, 0.5).unwrap();
    w.add_channel_with(&g, Some(&i), |c| {
        c.name = Some("s".into());
        c.data_type = DataType::SignedIntegerLE;
        c.bit_count = 16;
        c.byte_offset = 21;
    })
    .unwrap();
    g
}

fn mixed_record(i: usize) -> [DecodedValue; 4] {
    [
        float(i as f64 * 1e-3),
        float(i as f64 * 0.25),
        DecodedValue::UnsignedInteger(i as u64 * 3),
        DecodedValue::SignedInteger(-(i as i64 % 1000)),
    ]
}

#[test]
fn one_group_in_columns_batches_and_records() {
    let paths = same_data("one_group", |w| {
        let g = mixed_group(w, "G");
        w.start_data_block(&g).unwrap();
        let rows = 500_000;
        let time: Vec<f64> = (0..rows).map(|i| i as f64 * 1e-3).collect();
        let f: Vec<f32> = (0..rows).map(|i| i as f32 * 0.25).collect();
        let i: Vec<u64> = (0..rows as u64).map(|i| i * 3).collect();
        let s: Vec<i64> = (0..rows as i64).map(|i| -(i % 1000)).collect();
        for part in [0..10, 10..rows / 2, rows / 2..rows] {
            w.write_columns(
                &g,
                &[
                    ColumnData::F64(&time[part.clone()]),
                    ColumnData::F32(&f[part.clone()]),
                    ColumnData::U64(&i[part.clone()]),
                    ColumnData::I64(&s[part]),
                ],
            )
            .unwrap();
        }
        let batch: Vec<_> = (rows..rows + 200_000).map(mixed_record).collect();
        w.write_records(&g, batch.iter().map(|r| &r[..])).unwrap();
        for i in rows + 200_000..rows + 400_000 {
            w.write_record(&g, &mixed_record(i)).unwrap();
        }
    });
    let [plain, compressed] = paths.map(|path| std::fs::read(path).unwrap());
    // The same blocks of 4 MB, all but the last equally long, in one list.
    let sizes = block_sizes(&compressed);
    assert_eq!(sizes, block_sizes(&plain));
    assert_eq!(sizes[0].len(), 5);
    assert!(sizes[0][..4].iter().all(|&size| size == (BLOCK - 24) / 23 * 23));
    assert!(
        compressed.len() * 3 < plain.len(),
        "{} of {}",
        compressed.len(),
        plain.len()
    );
}

#[test]
fn groups_that_take_turns_fill_whole_blocks() {
    let paths = same_data("turns", |w| {
        let ids = ["A", "B", "C"].map(|name| mixed_group(w, name));
        ids.iter().for_each(|g| w.start_data_block(g).unwrap());
        for i in 0..200_000 {
            w.write_record(&ids[0], &mixed_record(i)).unwrap();
            w.write_record(&ids[1], &mixed_record(i + 7)).unwrap();
            if i % 10 == 0 {
                w.write_record(&ids[2], &mixed_record(i)).unwrap();
            }
        }
    });
    let file = std::fs::read(&paths[1]).unwrap();
    assert_eq!(block_sizes(&file).iter().map(Vec::len).collect::<Vec<_>>(), [2, 2, 1]);
}

#[test]
fn text_and_bytes() {
    let paths = same_data("text", |w| {
        let ids = [0; 2].map(|_| text_group(w));
        ids.iter().for_each(|g| w.start_data_block(g).unwrap());
        for i in 0..30_000 {
            w.write_record(&ids[i % 2], &text_record(i)).unwrap();
            if i % 5000 == 0 {
                let refused = [float(0.0), DecodedValue::String("lost".into()), float(1.0)];
                w.write_record(&ids[i % 2], &refused).unwrap_err();
            }
        }
        let batch: Vec<_> = (0..20_000).map(text_record).collect();
        w.write_records(&ids[0], batch.iter().map(|r| &r[..])).unwrap();
    });
    let [plain, compressed] = paths.map(|path| std::fs::read(path).unwrap());
    assert!(compressed.len() * 5 < plain.len());
    // At most 4 MB of text wait for each other, so records come along with it.
    for blocks in block_sizes(&compressed) {
        assert!((4..=12).contains(&blocks.len()), "{blocks:?}");
    }
}

#[test]
fn values_and_records_larger_than_a_block() {
    same_data("larger", |w| {
        let texts = text_group(w);
        let g = w.add_channel_group(None).unwrap();
        w.add_channel_with(&g, None, |c| {
            c.name = Some("large".into());
            c.data_type = DataType::ByteArray;
            c.bit_count = 5_000_000 * 8;
        })
        .unwrap();
        w.start_data_block(&texts).unwrap();
        w.start_data_block(&g).unwrap();
        for i in 0..4 {
            let sizes = [1, 9_000_000, BLOCK - 28, 0];
            let text = DecodedValue::String("ab".repeat(sizes[i] / 2));
            let bytes = DecodedValue::ByteArray(vec![i as u8; sizes[3 - i]]);
            w.write_record(&texts, &[float(i as f64), text, bytes]).unwrap();
            w.write_record(&g, &[DecodedValue::ByteArray(vec![i as u8; 5_000_000])])
                .unwrap();
        }
    });
}

#[test]
fn exact_block_boundaries() {
    let per_block = (BLOCK - 24) / 8;
    let path = tmp("boundaries.mf4");
    for rows in [
        per_block - 1,
        per_block,
        per_block + 1,
        2 * per_block,
        2 * per_block + 1,
    ] {
        for flush in [false, true] {
            let mut w = compressing(&path);
            let g = start(&mut w, 1, 0).remove(0);
            w.write_columns(&g, &[ColumnData::F64(&count_up(rows))]).unwrap();
            if flush {
                w.flush(false).unwrap();
                assert_eq!(live(&path), [count_up(rows)]);
            }
            w.finalize().unwrap();
            assert_eq!(finished(&path), [count_up(rows)]);
            let file = std::fs::read(&path).unwrap();
            let expected: Vec<usize> = (0..rows)
                .step_by(per_block)
                .map(|i| 8 * per_block.min(rows - i))
                .collect();
            assert_eq!(block_sizes(&file), [expected]);
            assert_eq!(count(&file, b"##HL") > 0, rows > per_block);
        }
    }
}

#[test]
fn records_of_no_or_one_byte_and_groups_without_records() {
    let path = tmp("no_bytes_compressed.mf4");
    let mut w = compressing(&path);
    w.init_mdf_file().unwrap();
    let virtual_group = w.add_channel_group(None).unwrap();
    w.add_channel_with(&virtual_group, None, |c| {
        c.name = Some("v".into());
        c.channel_type = 3;
        c.sync_type = 1;
        c.data_type = DataType::UnsignedIntegerLE;
    })
    .unwrap();
    let byte = w.add_channel_group(None).unwrap();
    w.add_channel_with(&byte, None, |c| {
        c.name = Some("v".into());
        c.data_type = DataType::UnsignedIntegerLE;
        c.bit_count = 8;
    })
    .unwrap();
    let empty = w.add_channel_group(None).unwrap();
    w.add_float_channel(&empty, "v").unwrap();
    let empty_text = text_group(&mut w);
    w.start_data_block_for_cg_raw(&virtual_group, 0, 0, 0).unwrap();
    [&byte, &empty, &empty_text]
        .iter()
        .for_each(|g| w.start_data_block(g).unwrap());
    for i in 0..5 {
        w.write_raw_record(&virtual_group, &[]).unwrap();
        w.write_record_u64(&byte, &[i]).unwrap();
        w.flush(false).unwrap();
        let counts: Vec<u64> = groups(&std::fs::read(&path).unwrap()).iter().map(|g| g.1).collect();
        assert_eq!(counts, [i + 1, i + 1, 0, 0]);
        assert_eq!(
            live(&path)[..3],
            [count_up(i as usize + 1), count_up(i as usize + 1), vec![]]
        );
    }
    // A group without records can be started again.
    w.finish_data_block(&empty).unwrap();
    w.start_data_block(&empty).unwrap();
    w.finish_data_block(&empty).unwrap();
    w.finalize().unwrap();
    let file = std::fs::read(&path).unwrap();
    assert_eq!(finished(&path), [count_up(5), count_up(5), vec![], vec![]]);
    assert_eq!(block_sizes(&file)[1..], [vec![1; 5], vec![0], vec![0]]);
    let options = ReadOptions::new().group(3);
    assert!(
        Mdf::from_bytes(file)
            .unwrap()
            .read("s", &options)
            .unwrap()
            .values
            .is_empty()
    );
    assert!(
        MdfIndex::from_file(&path)
            .unwrap()
            .read("s", &options)
            .unwrap()
            .values
            .is_empty()
    );
}

#[test]
fn compression_must_be_chosen_before_the_data() {
    let refused = |w: &mut MdfWriter| {
        for enabled in [false, true] {
            assert!(matches!(w.set_compression(enabled), Err(MdfError::InvalidArgument(_))));
        }
    };
    let mut w = MdfWriter::new(&tmp("too_late.mf4")).unwrap();
    w.set_compression(true).unwrap();
    w.set_compression(false).unwrap();
    w.init_mdf_file().unwrap();
    let g = text_group(&mut w);
    w.set_compression(true).unwrap();
    w.start_data_block(&g).unwrap();
    refused(&mut w);
    w.finish_data_block(&g).unwrap();
    refused(&mut w);
    let mut w = MdfWriter::new(&tmp("too_late.mf4")).unwrap();
    w.init_mdf_file().unwrap();
    let g = w.add_channel_group(None).unwrap();
    let s = w.add_string_channel(&g, "s").unwrap();
    w.start_signal_data_block(&s).unwrap();
    refused(&mut w);
}

/// Full blocks appear as soon as they are compressed, without a flush.
#[test]
fn full_blocks_are_readable_without_a_flush() {
    let path = tmp("compressed_full_blocks.mf4");
    let mut w = compressing(&path);
    let ids = start(&mut w, 2, 0);
    let per_block = (BLOCK - 24) / 8;
    let values = count_up(4 * per_block);
    w.flush(false).unwrap();
    write(&mut w, &ids[1], 0..3, 0);
    w.write_columns(&ids[0], &[ColumnData::F64(&values[..3 * per_block])])
        .unwrap();
    let start = Instant::now();
    let mut rows = 3 * per_block;
    loop {
        // Any write call collects what is ready.
        write(&mut w, &ids[0], rows..rows + 1, 0);
        rows += 1;
        let seen = live(&path);
        let blocks = seen[0].len() / per_block;
        assert!(seen[0] == values[..blocks * per_block] && seen[1].is_empty());
        if blocks == 3 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
    w.flush(true).unwrap();
    assert!(live(&path) == [values[..rows].to_vec(), count_up(3)]);
    w.finalize().unwrap();
    assert!(finished(&path) == [values[..rows].to_vec(), count_up(3)]);
}

#[test]
fn every_record_is_readable_after_a_flush() {
    let path = tmp("compressed_flush.mf4");
    for capacity in [1 << 20, 100, 0] {
        let mut w = MdfWriter::new_with_capacity(&path, capacity).unwrap();
        w.set_compression(true).unwrap();
        w.init_mdf_file().unwrap();
        let ids = [0; 3].map(|_| text_group(&mut w));
        ids.iter().for_each(|g| w.start_data_block(g).unwrap());
        w.flush(false).unwrap();
        check_text_records(live_file(&path), &[0, 0, 0]);
        let mut counts = [0; 3];
        for step in 0..60 {
            let group = if step < 30 { step % 2 } else { 0 };
            w.write_record(&ids[group], &text_record(counts[group])).unwrap();
            counts[group] += 1;
            if step < 20 || step % 7 == 0 {
                w.flush(false).unwrap();
                check_text_records(live_file(&path), &counts);
                let size = w.offset();
                w.flush(false).unwrap();
                assert_eq!(w.offset(), size, "nothing new to write");
            }
        }
        // More groups and other blocks between the data.
        w.finish_data_block(&ids[0]).unwrap();
        let late = text_group(&mut w);
        w.start_data_block(&late).unwrap();
        w.write_record(&late, &text_record(0)).unwrap();
        w.flush(false).unwrap();
        let counts = [counts[0], counts[1], 0, 1];
        check_text_records(live_file(&path), &counts);
        w.add_attachment("a.txt", b"a", None, None, false).unwrap_err();
        for g in [&ids[1], &ids[2], &late] {
            w.finish_data_block(g).unwrap();
        }
        w.add_attachment("a.txt", b"attached", None, None, false).unwrap();
        check_text_records(live_file(&path), &counts);
        w.finalize().unwrap();
        check_text_records(std::fs::read(&path).unwrap(), &counts);
        assert_eq!(Mdf::from_file(&path).unwrap().attachment_data(0).unwrap(), b"attached");
    }
}

#[test]
fn an_interval_and_a_dropped_writer() {
    let path = tmp("compressed_interval.mf4");
    let mut w = compressing(&path);
    w.init_mdf_file().unwrap();
    let g = text_group(&mut w);
    w.start_data_block(&g).unwrap();
    w.set_flush_interval(Some(0.0), false).unwrap();
    for i in 0..20 {
        w.write_record(&g, &text_record(i)).unwrap();
        check_text_records(live_file(&path), &[i + 1]);
    }
    w.set_flush_interval(None, false).unwrap();
    let batch: Vec<_> = (20..30_000).map(text_record).collect();
    w.write_records(&g, batch.iter().map(|r| &r[..])).unwrap();
    // What is published stays, whatever the threads are doing.
    drop(w);
    let file = live_file(&path);
    let records = groups(&file)[0].1 as usize;
    assert!((20..30_000).contains(&records));
    check_text_records(file, &[records]);
}

#[test]
fn a_mapped_file_can_be_compressed() {
    let path = tmp("compressed_mapped.mf4");
    let mut w = MdfWriter::new_mmap(&path, 100_000).unwrap();
    w.set_compression(true).unwrap();
    let ids = start(&mut w, 2, 100);
    write(&mut w, &ids[0], 0..10, 100);
    write(&mut w, &ids[1], 0..5, 100);
    w.flush(true).unwrap();
    assert_eq!(live(&path), [count_up(10), count_up(5)]);
    // Too much for the file, even compressed.
    let mut seed = 1u64;
    let noise = (0..30_000).map(|_| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        DecodedValue::ByteArray((0..100).map(|i| (seed >> (i % 50)) as u8).collect())
    });
    let mut accepted = 10;
    for value in noise {
        accepted += usize::from(w.write_record(&ids[0], &[float(accepted as f64), value]).is_ok());
    }
    w.flush(false).unwrap_err();
    w.write_record(&ids[0], &record(0, 100)).unwrap_err();
    w.finish_data_block(&ids[0]).unwrap_err();
    w.write_record(&ids[0], &record(0, 100)).unwrap_err();
    w.finalize().unwrap_err();
    assert_eq!(live(&path), [count_up(10), count_up(5)]);
}

/// Raw records and values.
#[test]
fn raw_records_are_compressed_too() {
    let path = tmp("compressed_raw.mf4");
    for finish_records_first in [false, true] {
        let mut w = compressing(&path);
        w.init_mdf_file().unwrap();
        let g = w.add_channel_group(None).unwrap();
        w.add_float_channel(&g, "v").unwrap();
        let s = w.add_string_channel(&g, "s").unwrap();
        // The size from a corrupt file: nothing is allocated for it.
        let huge = w.add_channel_group(None).unwrap();
        w.add_float_channel(&huge, "v").unwrap();
        w.start_data_block_for_cg_raw(&huge, 0, u32::MAX, u32::MAX).unwrap();
        w.write_raw_record(&huge, &[0; 8]).unwrap_err();
        w.start_data_block_for_cg_raw(&g, 0, 16, 0).unwrap();
        w.start_signal_data_block(&s).unwrap();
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

#[test]
fn cut_merge_and_column_conversion_accept_compressed_files() {
    let recording = |w: &mut MdfWriter| {
        let g = w.add_channel_group(Some("G")).unwrap();
        w.add_time_channel(&g, "Time").unwrap();
        w.add_string_channel(&g, "s").unwrap();
        w.start_data_block(&g).unwrap();
        for i in 0..50_000 {
            let record = [float(i as f64 * 1e-3), DecodedValue::String(text(i))];
            w.write_record(&g, &record).unwrap();
            if i % 20_000 == 0 {
                w.flush(false).unwrap();
            }
        }
    };
    let paths = same_data("tools", recording);
    let later = same_data("tools_later", |w| {
        w.set_start_time(1_700_000_100_000_000_000).unwrap();
        recording(w);
    });
    let run = |tool: &str, work: &dyn Fn(&str, &str)| {
        let outputs = [0, 1].map(|i| {
            let out = tmp(&format!("tools_{tool}_{i}.mf4"));
            work(&paths[i], &out);
            out
        });
        assert_same_data(&outputs[0], &outputs[1]);
        // Cut and merge never compress.
        assert!(tool == "column" || count(&std::fs::read(&outputs[1]).unwrap(), b"##DZ") == 0);
    };
    run("cut", &|input, out| cut_mdf_by_time(input, out, 3.0, 40.0).unwrap());
    run("merge", &|input, out| merge_files(out, input, &later[1]).unwrap());
    run("column", &|input, out| {
        to_column_oriented(input, out, &Default::default()).unwrap();
    });
}

/// Texts, flushes, full blocks and alternation. Returns the first operation
/// after the setup, the accepted records and whether the file was finalized.
fn story(shared: &Shared, large: &DecodedValue) -> (usize, [Vec<usize>; 2], bool) {
    let mut w = MdfWriter::new_from_writer(shared.clone());
    w.set_compression(true).unwrap();
    w.init_mdf_file().unwrap();
    let ids = [0; 2].map(|_| text_group(&mut w));
    ids.iter().for_each(|g| w.start_data_block(g).unwrap());
    let first = shared.0.borrow().done;
    shared.0.borrow_mut().check = true;
    let mut accepted = [Vec::new(), Vec::new()];
    for i in 0..16 {
        let group = usize::from(i % 5 == 2 || i == 8);
        let mut record = text_record(i);
        if (4..10).contains(&i) {
            record[2] = large.clone();
        }
        let written = if i % 4 == 3 {
            w.write_records(&ids[group], [&record[..]])
        } else {
            w.write_record(&ids[group], &record)
        };
        if written.is_ok() {
            accepted[group].push(i);
        }
        if matches!(i, 1 | 3 | 9 | 13) {
            let _ = w.flush(false);
        }
    }
    let _ = w.finish_data_block(&ids[1]);
    (first, accepted, w.finalize().is_ok())
}

/// Every operation fails once, alone or with all after it. How many there are
/// depends on how fast the threads are.
#[test]
fn records_before_an_error_stay_readable() {
    let large = DecodedValue::ByteArray(vec![7; 1_500_000]);
    let probe = Shared::default();
    let (first, accepted, finalized) = story(&probe, &large);
    assert!(finalized && accepted[0].len() + accepted[1].len() == 16);
    let last = probe.0.borrow().done + 5;
    assert!(last - first > 60, "{first}..{last}");
    let mut complete = 0;
    for n in first..last {
        for end in [n + 1, usize::MAX] {
            let shared = Shared::failing(n..end);
            let (_, accepted, finalized) = story(&shared, &large);
            let file = shared.bytes();
            let marked = is_marked(&file);
            // The very last operation flushes the writer with the complete file.
            let last = shared.0.borrow().done == n + 1;
            assert!(marked != finalized || !marked && last, "operation {n}");
            complete += usize::from(finalized);
            // Behind only when writing the count itself failed.
            for (_, count, records) in groups(&file) {
                assert!(count == records || count < records && marked, "operation {n}");
            }
            let mdf = Mdf::from_bytes(as_finished(file)).unwrap();
            for (group, accepted) in accepted.iter().enumerate() {
                let options = ReadOptions::new().group(group);
                let texts = mdf.read("s", &options).unwrap().values;
                let bytes = mdf.read("b", &options).unwrap().values;
                assert!(texts.len() <= accepted.len() && (marked || texts.len() == accepted.len()));
                for ((text, bytes), &i) in texts.iter().zip(&bytes).zip(accepted) {
                    let [_, expected, small] = text_record(i);
                    let expected_bytes = if (4..10).contains(&i) { &large } else { &small };
                    assert!(*text == Some(expected), "operation {n}: text of record {i}");
                    assert!(
                        bytes.as_ref() == Some(expected_bytes),
                        "operation {n}: bytes of record {i}"
                    );
                }
            }
        }
    }
    // Nothing is lost to an error that passes.
    assert!(complete > 20, "{complete}");
}
