//! Raw CAN frames in the layout of ASAM bus logging.

mod common;

use common::*;
use mf4_rs::{CanFrame, DecodedValue, Mdf, MdfError, MdfIndex, MdfWriter, ReadOptions, repair_file};

const COUNT: usize = 30;

/// Frame `i`: all lengths from 0 to 8, both kinds of ID, both directions.
fn frame(i: usize, data: &[u8]) -> CanFrame<'_> {
    let extended = i.is_multiple_of(2);
    let id = if extended { 0x1fff_ffff - i } else { 0x7ff - i } as u32;
    CanFrame::new(i as f64 * 0.5, (i % 3) as u8 + 1, id, &data[..i % 9])
        .extended(extended)
        .transmitted(i.is_multiple_of(5))
}

const DATA: [u8; 8] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0xff];

fn write_frames(w: &mut MdfWriter, group: &str, frames: std::ops::Range<usize>) {
    for i in frames {
        w.write_can_frame(group, &frame(i, &DATA)).unwrap();
    }
}

fn check(path: &str, frame_type: &str) {
    let mdf = Mdf::from_file(path).unwrap();
    let index = MdfIndex::from_file(path).unwrap();
    let options = ReadOptions::new().group(frame_type);
    let whole = |member: &str, expected: fn(&CanFrame) -> u32| {
        let name = format!("{frame_type}.{member}");
        let expected: Vec<f64> = (0..COUNT).map(|i| expected(&frame(i, &DATA)).into()).collect();
        assert_eq!(mdf.values(&name, &options).unwrap(), expected, "{name}");
        assert_eq!(index.values(&name, &options).unwrap(), expected, "{name}");
    };
    whole("BusChannel", |f| f.bus_channel.into());
    whole("ID", |f| f.id);
    whole("IDE", |f| f.extended.into());
    whole("DLC", |f| f.data.len() as u32);
    whole("DataLength", |f| f.data.len() as u32);
    whole("Dir", |f| f.transmitted.into());
    let data = mdf.read(&format!("{frame_type}.DataBytes"), &options).unwrap();
    for (i, value) in data.values.iter().enumerate() {
        let mut bytes = DATA[..i % 9].to_vec();
        bytes.resize(8, 0);
        assert_eq!(*value, Some(DecodedValue::ByteArray(bytes)));
        assert_eq!(data.timestamps[i], i as f64 * 0.5);
    }
    assert_eq!(data.values.len(), COUNT);
    let group = mdf.group(frame_type).unwrap().unwrap();
    assert_eq!(group.master_channel.as_deref(), Some("Timestamp"));
    assert_eq!(group.channels.len(), 9);
    assert_eq!(group.source.unwrap().bus_type, "CAN");
}

/// Added while recording, as the first frame may come at any time.
#[test]
fn frames_are_read_back() {
    for (compressed, finalized) in [(false, false), (false, true), (true, false), (true, true)] {
        let path = tmp(&format!("can_{compressed}_{finalized}.mf4"));
        let mut w = MdfWriter::new(&path).unwrap();
        w.set_compression(compressed).unwrap();
        w.init_mdf_file().unwrap();
        w.flush(true).unwrap();
        let groups = ["CAN_DataFrame", "CAN_ErrorFrame"].map(|frame_type| {
            let group = w.add_can_group(frame_type, None).unwrap();
            w.start_data_block(&group).unwrap();
            write_frames(&mut w, &group, 0..10);
            group
        });
        w.flush(true).unwrap();
        for group in &groups {
            write_frames(&mut w, group, 10..COUNT);
        }
        w.flush(false).unwrap();
        if finalized {
            w.finalize().unwrap();
        } else {
            drop(w);
        }
        let repaired = format!("{path}.repaired.mf4");
        repair_file(&path, &repaired).unwrap();
        for path in [&path, &repaired] {
            check(path, "CAN_DataFrame");
            check(path, "CAN_ErrorFrame");
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[test]
fn wrong_calls_are_refused() {
    let shared = Shared::default();
    let mut w = MdfWriter::new_from_writer(shared.clone());
    w.init_mdf_file().unwrap();
    let refused = |result: Result<(), MdfError>, part: &str| match result {
        Err(MdfError::InvalidArgument(message)) => assert!(message.contains(part), "{message}"),
        other => panic!("{part}: {other:?}"),
    };
    refused(w.add_can_group("CAN_RemoteFrame", None).map(drop), "frame type");
    let can = w.add_can_group("CAN_DataFrame", Some("CAN1")).unwrap();
    refused(
        w.write_can_frame(&can, &CanFrame::new(0.0, 1, 1, &[])),
        "no open data block",
    );
    refused(w.add_float_channel(&can, "more").map(drop), "no other channels");
    w.start_data_block(&can).unwrap();
    let other = w.add_channel_group(None).unwrap();
    w.add_time_channel(&other, "t").unwrap();
    w.start_data_block(&other).unwrap();

    refused(
        w.write_can_frame(&other, &CanFrame::new(0.0, 1, 1, &[])),
        "add_can_group",
    );
    refused(w.write_can_frame(&can, &CanFrame::new(0.0, 1, 0x800, &[])), "11 bits");
    let extended = CanFrame::new(0.0, 1, 1 << 29, &[]).extended(true);
    refused(w.write_can_frame(&can, &extended), "29 bits");
    refused(
        w.write_can_frame(&can, &CanFrame::new(0.0, 1, 1, &[0; 9])),
        "8 data bytes",
    );
    w.write_can_frame(&can, &CanFrame::new(0.0, 1, 0x7ff, &[])).unwrap();
    w.finalize().unwrap();
    let group = Mdf::from_bytes(shared.bytes()).unwrap().group("CAN1").unwrap().unwrap();
    assert_eq!(group.record_count, 1);
}
