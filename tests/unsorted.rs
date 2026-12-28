//! Unsorted files: one data group with the records of several channel groups,
//! told apart by their ids, as data loggers write them.

mod common;

use common::logger::{CHANNELS, Logger, expected, time};
use common::{put_u64, tmp};
use mf4_rs::column::{ColumnOptions, to_column_oriented_bytes};
use mf4_rs::index::SliceRangeReader;
use mf4_rs::{DecodedValue, FileLayout, Mdf, MdfError, MdfIndex, ReadOptions, RepairReport, Signal};
use mf4_rs::{cut_mdf_by_time, merge_files, repair_file};

fn variants() -> Vec<Logger> {
    let mut all = Vec::new();
    for id_len in [1, 2, 4, 8] {
        for (block, compressed) in [(0, false), (0, true), (97, false), (7, false), (500, true)] {
            all.push(Logger {
                id_len,
                block,
                compressed,
                ..Default::default()
            });
        }
    }
    // Not finalized: opened as if they were.
    for i in 0..all.len() {
        let Logger {
            id_len,
            block,
            compressed,
            ..
        } = all[i];
        all.push(Logger {
            id_len,
            block,
            compressed,
            open: true,
            ..Default::default()
        });
    }
    // Several places to start from, and runs decoded on several cores.
    for (compressed, open) in [(true, false), (false, true)] {
        all.push(Logger {
            block: 300_001,
            compressed,
            open,
            frames: 25_000,
            ..Default::default()
        });
    }
    all
}

fn options(group: &str) -> ReadOptions {
    ReadOptions::new().group(group)
}

/// The three ways to read, which must agree.
struct Readers {
    mdf: Mdf,
    index: MdfIndex,
    loaded: MdfIndex,
    bytes: Vec<u8>,
    path: String,
}

impl Readers {
    fn new(name: &str, bytes: Vec<u8>) -> Result<Self, MdfError> {
        let path = tmp(name);
        std::fs::write(&path, &bytes)?;
        let index = MdfIndex::from_file(&path)?;
        let mut loaded = MdfIndex::from_json(&index.to_json()?)?;
        loaded.set_source(path.as_str());
        Ok(Readers {
            mdf: Mdf::from_file(&path)?,
            index,
            loaded,
            bytes,
            path,
        })
    }

    fn read_many(&self, names: &[&str], options: &ReadOptions) -> Result<Vec<Signal>, MdfError> {
        let signals = self.mdf.read_many(names, options)?;
        let mut custom = self.index.open(SliceRangeReader::new(self.bytes.clone()));
        let mut others = vec![
            self.index.read_many(names, options)?,
            self.loaded.read_many(names, options)?,
            custom.read_many(names, options)?,
        ];
        let single = |read: &dyn Fn(&str) -> Result<Signal, MdfError>| {
            names.iter().map(|n| read(n)).collect::<Result<Vec<_>, _>>()
        };
        others.push(single(&|name| self.mdf.read(name, options))?);
        others.push(single(&|name| self.index.read(name, options))?);
        for other in &others {
            for (a, b) in signals.iter().zip(other) {
                assert_eq!(a.timestamps, b.timestamps, "{}", a.name);
                assert!(a.values == b.values, "{}", a.name);
            }
        }
        for (name, signal) in names.iter().zip(&signals) {
            let plain = self.mdf.values(name, options)?;
            let index = self.index.values(name, options)?;
            assert_eq!(plain.len(), signal.values.len());
            assert!(plain.iter().map(|v| v.to_bits()).eq(index.iter().map(|v| v.to_bits())));
        }
        Ok(signals)
    }
}

/// Repair the file at `path`. The result is sorted, holds the same, and is
/// left alone by a second repair.
fn sorted(path: &str, bytes: &[u8]) -> Result<RepairReport, MdfError> {
    let output = format!("{path}.sorted");
    let report = repair_file(path, &output)?;
    assert!(std::fs::read(path)? == bytes);
    common::assert_opens_like(path, &output);
    let sorted = std::fs::read(&output)?;
    let between = |bytes: &[u8]| -> Vec<usize> {
        let found = bytes.windows(8).enumerate().filter(|(_, w)| w == b"between\0");
        found.map(|(at, _)| at).collect()
    };
    assert_eq!(between(&sorted), between(bytes));
    MdfIndex::from_bytes(sorted.clone())?;
    for block in FileLayout::from_bytes(&sorted)?.blocks {
        let at = block.offset as usize;
        match block.block_type.as_str() {
            "##DG" => assert_eq!(sorted[at + 56], 0),
            "##CG" => assert_eq!((sorted[at + 24], sorted[at + 88] & 1), (0, 0)),
            _ => {}
        }
    }
    let again = format!("{path}.again");
    let second = repair_file(&output, &again)?;
    assert_eq!((second.records, second.recovered_records), (report.records, 0));
    assert!(sorted == std::fs::read(&again)?);
    Ok(report)
}

#[test]
fn every_reader_sorts_the_records() -> Result<(), MdfError> {
    for (i, file) in variants().iter().enumerate() {
        let readers = Readers::new(&format!("unsorted_{i}.mf4"), file.build())?;
        let report = sorted(&readers.path, &readers.bytes)?;
        let frames = file.frames as u64;
        assert_eq!(report.records, frames + frames.div_ceil(3));
        // Not listed are the records in a last block that states no length.
        match (file.open && !file.compressed, file.block) {
            (true, 0) => assert_eq!(report.recovered_records, report.records),
            (true, _) => assert!(report.recovered_records < report.records),
            _ => assert_eq!(report.recovered_records, 0),
        }
        assert!(report.lost_channels.is_empty());
        // What lies between large blocks belongs to nothing that is known.
        assert!(report.dropped_bytes == 0 || file.open && file.block > 1000);
        assert_eq!(readers.mdf.finalized(), !file.open);
        assert_eq!(readers.index.finalized(), !file.open);
        assert_eq!(readers.loaded.finalized(), !file.open);
        // The groups that only hold texts are not shown.
        let names: Vec<_> = readers.mdf.groups()?.into_iter().map(|g| g.name.unwrap()).collect();
        assert_eq!(names, ["CAN", "LIN", "Empty"]);
        assert_eq!(readers.index.groups()?.len(), 3);
        for group in ["CAN", "LIN"] {
            let channels: Vec<&str> = CHANNELS.iter().filter(|c| c.0 == group).map(|c| c.1).collect();
            let times = expected(group, "Time", file.frames);
            let all = readers.read_many(&channels, &options(group))?;
            for (signal, name) in all.iter().zip(&channels) {
                assert!(
                    signal.values == expected(group, name, file.frames),
                    "{group}/{name}, {i}"
                );
                let axis = signal.timestamps.iter().map(|&t| Some(DecodedValue::Float(t)));
                assert!(*name == "Time" || axis.eq(times.iter().cloned()));
            }
            let records = times.len() as u64;
            let windows = [(records / 2, 11), (0, 1), (3, 20), (records - 1, 1), (5, 0)];
            for &(start, count) in &windows[..if file.block > 1000 { 1 } else { 5 }] {
                let part = readers.read_many(&channels, &options(group).records(start, count))?;
                for (part, all) in part.iter().zip(&all) {
                    let range = start as usize..(start + count) as usize;
                    assert!(part.values == all.values[range], "{group}/{}, {start}", part.name);
                }
            }
            let (from, to) = (time(file.frames / 4), time(file.frames / 3));
            let part = readers.read_many(&channels, &options(group).time(Some(from), Some(to)))?;
            let inside = |t: &&f64| **t >= from && **t <= to;
            assert_eq!(
                part[1].timestamps.len(),
                all[1].timestamps.iter().filter(inside).count()
            );
            assert!(part[1].timestamps.iter().all(|t| inside(&t)));
        }
        for range in [
            readers.mdf.time_range("ID", None)?,
            readers.index.time_range("ID", None)?,
        ] {
            let range = range.unwrap();
            assert_eq!((range.start, range.end), (time(0), time(file.frames - 1)));
        }
        assert!(readers.read_many(&["Time"], &options("Empty"))?[0].values.is_empty());
    }
    Ok(())
}

#[test]
fn a_cut_off_last_record_is_left_out() -> Result<(), MdfError> {
    let file = Logger {
        frames: 5,
        ..Default::default()
    };
    let (records, mut whole) = (file.records(), 0);
    let ends: Vec<usize> = records
        .iter()
        .map(|r| {
            whole += r.len();
            whole
        })
        .collect();
    let data = records.concat();
    for cut in 0..=data.len() {
        let mdf = Mdf::from_bytes(file.build_from(&data[..cut]))?;
        let complete = &records[..ends.partition_point(|&end| end <= cut)];
        let frames = complete.iter().filter(|r| r[0] == 1).count();
        assert_eq!(mdf.values("ID", None)?.len(), frames, "{cut}");
        assert_eq!(mdf.values("Checked", None)?.len(), frames, "{cut}");
        // A frame without its data, which comes after it, is an error.
        let data = mdf.read("Data", None);
        match complete.iter().filter(|r| r[0] == 2).count() == frames {
            true => assert!(data?.values == expected("CAN", "Data", frames)),
            false => assert!(matches!(data, Err(MdfError::InvalidFile(_))), "{cut}"),
        }
    }
    Ok(())
}

/// A file that was not finalized gives the frames whose texts are there too,
/// wherever it ends.
#[test]
fn an_unfinished_file_that_ends_anywhere() -> Result<(), MdfError> {
    let file = Logger {
        frames: 6,
        open: true,
        ..Default::default()
    };
    let records = file.records();
    let bytes = file.build();
    let start = bytes.len() - records.concat().len();
    for cut in start..=bytes.len() {
        for zeros in [0, 1, 100] {
            let mut end = start;
            let mut counts = [0; 5];
            for record in &records {
                end += record.len();
                if end > cut {
                    break;
                }
                counts[record[0] as usize] += 1;
            }
            let mut input = bytes[..cut].to_vec();
            input.resize(cut + zeros, 0);
            let what = format!("{} bytes and {zeros} zeros", cut - start);
            let Ok(readers) = Readers::new("unfinished_anywhere.mf4", input) else {
                // Zeros that complete a length make what follows look like ids.
                assert!(zeros > 0, "{what}");
                continue;
            };
            sorted(&readers.path, &readers.bytes)?;
            let [_, frames, datas, lins, notes] = counts;
            // With no text at all, the frames are kept without.
            let whole = if datas == 0 {
                frames.min(notes)
            } else {
                frames.min(datas).min(notes)
            };
            let names = ["Time", "ID", "Data", "Note", "Checked"];
            let signals = readers.read_many(&names, &options("CAN"))?;
            if zeros > 0 {
                // Zeros can complete the last record, or cost it its text.
                assert!(signals[0].values.len() + 1 >= whole, "{what}");
                continue;
            }
            for signal in &signals {
                match signal.name == "Data" && datas == 0 {
                    true => assert_eq!(signal.values, vec![None; whole], "{what}"),
                    false => assert_eq!(signal.values, expected("CAN", &signal.name, whole), "{what}"),
                }
            }
            let info = readers.mdf.group("CAN")?.unwrap();
            assert_eq!(info.record_count, whole as u64);
            assert_eq!(readers.mdf.values("Value", None)?.len(), lins, "{what}");
        }
    }
    Ok(())
}

#[test]
fn damaged_records() -> Result<(), MdfError> {
    let file = Logger::default();
    let records = file.records().concat();
    // An id that no group has.
    let mut unknown = records.clone();
    unknown[0] = 99;
    // A text that claims to be longer than the data.
    let mut long = records.clone();
    long[1..5].copy_from_slice(&[0xff; 4]);
    // Two groups with the same id.
    let mut twice = file.build();
    let find = |id: u8| {
        let mut wanted = [0u8; 8];
        wanted[0] = id;
        let blocks = twice.windows(4).enumerate().filter(|(_, w)| w == b"##CG");
        let mut groups = blocks.map(|(at, _)| at + 72);
        groups.find(|&at| twice[at..at + 8] == wanted).unwrap()
    };
    let lin = find(3);
    put_u64(&mut twice, lin, 1);
    for (bytes, text) in [
        (file.build_from(&unknown), "unknown record id 99"),
        (twice, "duplicate record id 1"),
    ] {
        let path = tmp("unsorted_damaged.mf4");
        std::fs::write(&path, &bytes)?;
        let mdf = Mdf::from_file(&path)?;
        for error in [
            mdf.read("ID", None).err(),
            mdf.read_many(&["ID", "Data"], None).err(),
            MdfIndex::from_file(&path).err(),
        ] {
            assert!(error.as_ref().unwrap().to_string().contains(text), "{error:?}");
        }
    }
    let mdf = Mdf::from_bytes(file.build_from(&long))?;
    assert!(mdf.read("ID", None)?.values.is_empty());
    // Changed bytes give an error or other values, but never a panic.
    let [file, unfinished] = [false, true].map(|open| Logger {
        frames: 10,
        open,
        ..Default::default()
    });
    let dir = tempfile::tempdir_in("/dev/shm").unwrap_or_else(|_| tempfile::tempdir().unwrap());
    let [path, output] = ["in.mf4", "out.mf4"].map(|f| dir.path().join(f).to_str().unwrap().to_owned());
    for bytes in [file.build(), unfinished.build()] {
        for (at, value) in (168..bytes.len()).flat_map(|at| [(at, 0), (at, 0xff)]) {
            let mut bytes = bytes.clone();
            bytes[at] = value;
            std::fs::write(&path, &bytes)?;
            if repair_file(&path, &output).is_ok() {
                assert!(std::fs::metadata(&output)?.len() < 2 * bytes.len() as u64 + 1000);
                // Sorting a finished file corrects its counts.
                if common::is_unfinished(&bytes) {
                    common::assert_opens_like(&path, &output);
                }
            }
            if let Ok(mdf) = Mdf::from_bytes(bytes) {
                for (group, name) in CHANNELS {
                    let _ = mdf.read(name, &options(group));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn what_does_not_read_unsorted_files() -> Result<(), MdfError> {
    let bytes = Logger::default().build();
    let path = tmp("unsorted_refused.mf4");
    std::fs::write(&path, &bytes)?;
    let index = MdfIndex::from_file(&path)?;
    let out = tmp("unsorted_out.mf4");
    let errors = [
        cut_mdf_by_time(&path, &out, 0.0, 1.0).err(),
        merge_files(&out, &path, &path).err(),
        MdfIndex::from_bytes(bytes.clone()).err(),
        MdfIndex::from_range_reader(&mut SliceRangeReader::new(bytes.clone()), bytes.len() as u64).err(),
        index.byte_ranges("ID", None).err(),
    ];
    for error in errors {
        assert!(error.as_ref().unwrap().to_string().contains("repair_file"), "{error:?}");
        assert!(matches!(error, Some(MdfError::Unsupported(_))), "{error:?}");
    }
    // Older versions need the key that is left out, so they refuse the index.
    let json: serde_json::Value = serde_json::from_str(&index.to_json()?).unwrap();
    assert!(json["channel_groups"][0].get("data_blocks").is_none());
    // Every number that says where the records are is checked.
    let text = serde_json::to_string(&json["unsorted"]).unwrap();
    let digit = |i: usize| text.as_bytes().get(i).is_some_and(u8::is_ascii_digit);
    for start in (1..text.len()).filter(|&i| digit(i) && !digit(i - 1)) {
        let end = (start..).find(|&i| !digit(i)).unwrap();
        for other in ["0", "1", "18446744073709551615"] {
            let changed = [&text[..start], other, &text[end..]].concat();
            let mut json = json.clone();
            json["unsorted"] = serde_json::from_str(&changed).unwrap();
            if let Ok(mut index) = MdfIndex::from_json(&json.to_string()) {
                index.set_source(path.as_str());
                for (group, name) in CHANNELS {
                    let _ = index.read(name, &options(group));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn layout_and_column_converter() -> Result<(), MdfError> {
    let file = Logger::default();
    let bytes = file.build();
    let layout = Mdf::from_bytes(bytes.clone())?.file_layout()?;
    assert_eq!(layout.blocks.iter().filter(|b| b.block_type == "##CG").count(), 5);
    let mdf = Mdf::from_bytes(to_column_oriented_bytes(&bytes, &ColumnOptions::default())?.0)?;
    for (group, name) in [("CAN", "ID"), ("CAN", "Checked"), ("LIN", "Value")] {
        assert!(mdf.read(name, &options(group))?.values == expected(group, name, file.frames));
    }
    Ok(())
}

/// A sorted file can be cut and merged, also when it replaced its input.
#[test]
fn cut_and_merge_after_sorting() -> Result<(), MdfError> {
    for open in [false, true] {
        let file = Logger {
            open,
            ..Default::default()
        };
        let [path, first, second, merged] = ["in_place", "first", "second", "merged"].map(|n| tmp(&format!("{n}.mf4")));
        std::fs::write(&path, file.build())?;
        repair_file(&path, &path)?;
        cut_mdf_by_time(&path, &first, 0.0, time(49))?;
        cut_mdf_by_time(&path, &second, time(50), time(99))?;
        merge_files(&merged, &first, &second)?;
        let index = MdfIndex::from_file(&merged)?;
        for (group, name) in CHANNELS {
            let values = index.read(name, &options(group))?.values;
            assert!(values == expected(group, name, file.frames), "{group}/{name}");
        }
    }
    Ok(())
}
