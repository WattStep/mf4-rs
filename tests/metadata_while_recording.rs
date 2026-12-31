//! Attachments, conversions and groups can be added while records are being
//! written, and nothing written before or after them is lost.

mod common;

use common::*;
use mf4_rs::{DecodedValue, Mdf, MdfError, MdfIndex, MdfWriter, ReadOptions, repair_file};

const RECORDS: usize = 40;

/// How the records get into the file, and how the recording ends.
#[derive(Clone, Copy, Debug)]
struct Scenario {
    compressed: bool,
    raw: bool,
    sync: bool,
    finalized: bool,
}

fn add_group(w: &mut MdfWriter, name: &str, raw: bool) -> [String; 3] {
    let group = w.add_channel_group(Some(name)).unwrap();
    w.add_time_channel(&group, "t").unwrap();
    let speed = w.add_int_channel(&group, "speed").unwrap();
    let state = w.add_int_channel(&group, "state").unwrap();
    if raw {
        w.start_data_block_for_cg_raw(&group, 0, 24, 0).unwrap();
    } else {
        w.start_data_block(&group).unwrap();
    }
    [group, speed, state]
}

fn write_rows(w: &mut MdfWriter, group: &str, raw: bool, rows: std::ops::Range<usize>) {
    for i in rows {
        let (time, speed, state) = (i as f64, i as u64, i as u64 % 3);
        if raw {
            let record = [time.to_le_bytes(), speed.to_le_bytes(), state.to_le_bytes()].concat();
            w.write_raw_record(group, &record).unwrap();
        } else {
            let whole = DecodedValue::UnsignedInteger;
            w.write_record(group, &[float(time), whole(speed), whole(state)])
                .unwrap();
        }
    }
}

fn convert(w: &mut MdfWriter, speed: &str, state: &str) {
    w.add_linear_conversion(speed, -5.0, 0.5).unwrap();
    w.set_channel_unit(speed, "rpm").unwrap();
    w.set_channel_unit(speed, "km/h").unwrap();
    w.set_channel_comment(speed, "of the vehicle").unwrap();
    w.add_value_to_text_conversion(state, &[(0, "off"), (1, "on")], "fault")
        .unwrap();
}

/// The group named `name` has all its records, with the conversions.
fn check(path: &str, name: &str) {
    let options = ReadOptions::new().group(name);
    let speeds: Vec<f64> = (0..RECORDS).map(|i| i as f64 * 0.5 - 5.0).collect();
    let states: Vec<_> = (0..RECORDS)
        .map(|i| Some(DecodedValue::String(["off", "on", "fault"][i % 3].into())))
        .collect();
    let mdf = Mdf::from_file(path).unwrap();
    let speed = mdf.channel("speed", name).unwrap().unwrap();
    assert_eq!(
        (speed.unit.as_deref(), speed.comment.as_deref()),
        (Some("km/h"), Some("of the vehicle"))
    );
    let source = mdf.group(name).unwrap().unwrap().source.unwrap();
    assert_eq!((source.source_type.as_str(), source.bus_type.as_str()), ("BUS", "CAN"));
    assert_eq!((source.name.as_deref(), source.path), (Some(name), None));
    assert_eq!(mdf.values("t", &options).unwrap(), count_up(RECORDS));
    assert_eq!(mdf.values("speed", &options).unwrap(), speeds);
    assert_eq!(mdf.read("state", &options).unwrap().values, states);
    let index = MdfIndex::from_file(path).unwrap();
    assert_eq!(index.values("speed", &options).unwrap(), speeds);
    assert_eq!(index.read("state", &options).unwrap().values, states);
}

fn check_attachments(path: &str, database: &[u8]) {
    let mdf = Mdf::from_file(path).unwrap();
    let names: Vec<_> = (mdf.attachments().unwrap().into_iter()).map(|a| a.file_name).collect();
    assert_eq!(names, [Some("bus.dbc".into()), Some("packed.dbc".into())]);
    assert_eq!(mdf.attachment_data(0).unwrap(), database);
    assert_eq!(mdf.attachment_data(1).unwrap(), database);
}

fn run(scenario: Scenario) {
    let Scenario {
        compressed,
        raw,
        sync,
        finalized,
    } = scenario;
    // Larger than the buffer of the writer.
    let database: Vec<u8> = (0..3_000_000u64).map(|i| ((i * i) >> 7) as u8).collect();
    let path = tmp(&format!("metadata_{compressed}_{raw}_{sync}_{finalized}.mf4"));
    let mut w = MdfWriter::new(&path).unwrap();
    w.init_mdf_file().unwrap();
    w.set_compression(compressed).unwrap();
    let [first, speed, state] = add_group(&mut w, "first", raw);
    write_rows(&mut w, &first, raw, 0..10);
    w.flush(sync).unwrap();
    write_rows(&mut w, &first, raw, 10..20);

    assert_eq!(
        w.add_attachment("bus.dbc", &database, None, Some("the bus"), false)
            .unwrap(),
        0
    );
    write_rows(&mut w, &first, raw, 20..25);
    convert(&mut w, &speed, &state);
    w.set_file_comment("a recording").unwrap();
    w.set_channel_group_source(&first, "BUS", "CAN", Some("first"), None)
        .unwrap();
    let [second, speed, state] = add_group(&mut w, "second", raw);
    convert(&mut w, &speed, &state);
    w.set_channel_group_source(&second, "BUS", "CAN", Some("second"), None)
        .unwrap();
    for i in 0..RECORDS {
        write_rows(&mut w, &second, raw, i..i + 1);
        if (25..RECORDS).contains(&i) {
            write_rows(&mut w, &first, raw, i..i + 1);
        }
    }
    assert_eq!(w.add_attachment("packed.dbc", &database, None, None, true).unwrap(), 1);

    if finalized {
        w.finalize().unwrap();
    } else {
        w.flush(sync).unwrap();
        drop(w);
    }
    assert_eq!(is_marked(&std::fs::read(&path).unwrap()), !finalized);
    let repaired = tmp("metadata_repaired.mf4");
    let repaired = format!("{repaired}_{compressed}_{raw}_{sync}_{finalized}.mf4");
    repair_file(&path, &repaired).unwrap();
    for path in [&path, &repaired] {
        for name in ["first", "second"] {
            check(path, name);
        }
        check_attachments(path, &database);
        std::fs::remove_file(path).unwrap();
    }
}

/// Run `check` for a recording that is finalized, and one that is only flushed.
fn scenarios(raw: bool) {
    for compressed in [false, true] {
        for sync in [false, true] {
            for finalized in [false, true] {
                run(Scenario {
                    compressed,
                    raw,
                    sync,
                    finalized,
                });
            }
        }
    }
}

#[test]
fn metadata_between_records() {
    scenarios(false);
}

#[test]
fn metadata_between_raw_records() {
    scenarios(true);
}

/// With `sync`, a flush without new records still shows what was added.
#[test]
fn a_synced_flush_shows_metadata_without_new_records() {
    let path = tmp("metadata_only.mf4");
    let mut w = MdfWriter::new(&path).unwrap();
    w.init_mdf_file().unwrap();
    w.flush(true).unwrap();
    w.add_attachment("a.dbc", b"a", None, None, false).unwrap();
    w.add_channel_group(Some("later")).unwrap();
    w.flush(true).unwrap();
    let mdf = Mdf::from_file(&path).unwrap();
    assert_eq!(mdf.attachments().unwrap().len(), 1);
    assert_eq!(mdf.group("later").unwrap().unwrap().record_count, 0);
}

#[test]
fn metadata_needs_a_header_and_a_known_channel() {
    let mut w = MdfWriter::new_from_writer(std::io::Cursor::new(Vec::new()));
    let refused = |result: Result<(), MdfError>| assert!(matches!(result, Err(MdfError::InvalidArgument(_))));
    refused(w.add_attachment("a", b"a", None, None, false).map(drop));
    refused(w.set_file_comment("a"));
    w.init_mdf_file().unwrap();
    let [group, speed, _] = add_group(&mut w, "g", false);
    refused(w.add_linear_conversion(&group, 0.0, 1.0));
    refused(w.add_linear_conversion("cn_99", 0.0, 1.0));
    refused(w.set_channel_unit(&group, "V"));
    refused(w.set_channel_comment("cn_99", "a"));
    refused(w.set_channel_group_source(&speed, "BUS", "CAN", None, None));
    refused(w.set_channel_group_source(&group, "BUS", "UNKNOWN", None, None));
    refused(w.set_channel_group_source(&group, "can", "CAN", None, None));
}
