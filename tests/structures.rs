//! Structures: a channel whose composition is a list of `##CN` blocks. Their
//! members are ordinary channels after it, for every reader.

mod common;

use common::{cn_data, put_u64, raw_block, tmp};
use mf4_rs::index::SliceRangeReader;
use mf4_rs::{DecodedValue, Mdf, MdfError, MdfIndex, cut_mdf_by_time, merge_files};

const NAMES: [&str; 8] = ["Time", "Frame", "ID", "Flag", "Inner", "A", "B", "After"];

struct Built {
    bytes: Vec<u8>,
    /// Address of the `##CN` block of each of [`NAMES`].
    channels: [u64; 8],
}

/// Ten records of `Time, Frame { ID, Flag, Inner { A, B } }, After`.
fn build() -> Built {
    let mut f = vec![0u8; 168];
    f[..8].copy_from_slice(b"MDF     ");
    f[8..16].copy_from_slice(b"4.10    ");
    f[28..30].copy_from_slice(&410u16.to_le_bytes());
    let push = |f: &mut Vec<u8>, block: Vec<u8>| {
        f.extend_from_slice(&block);
        (f.len() - block.len()) as u64
    };
    // Type, sync, data type, byte offset, bits, bit offset.
    let layout = [
        (2, 1, 4, 0, 64, 0),
        (0, 0, 10, 8, 64, 0),
        (0, 0, 0, 8, 29, 0),
        (0, 0, 0, 11, 1, 5),
        (0, 0, 10, 12, 32, 0),
        (0, 0, 0, 12, 16, 0),
        (0, 0, 0, 14, 16, 0),
        (0, 0, 0, 16, 8, 0),
    ];
    let mut channels = [0; 8];
    for i in 0..8 {
        let name = push(&mut f, raw_block(b"##TX", &[], format!("{}\0", NAMES[i]).as_bytes()));
        let (kind, sync, data_type, at, bits, bit) = layout[i];
        let mut data = cn_data(kind, sync, data_type, at, bits, 0, 0);
        data[3] = bit;
        channels[i] = push(&mut f, raw_block(b"##CN", &[0, 0, name, 0, 0, 0, 0, 0], &data));
    }
    let next = |f: &mut Vec<u8>, from: usize, to: usize| put_u64(f, channels[from] as usize + 24, channels[to]);
    let member = |f: &mut Vec<u8>, of: usize, to: usize| put_u64(f, channels[of] as usize + 32, channels[to]);
    for (from, to) in [(0, 1), (1, 7), (2, 3), (3, 4), (5, 6)] {
        next(&mut f, from, to);
    }
    member(&mut f, 1, 2);
    member(&mut f, 4, 5);
    let mut records = Vec::new();
    for i in 0..10u32 {
        records.extend_from_slice(&f64::from(i).to_le_bytes());
        records.extend_from_slice(&((1000 + i) | (i % 2) << 29).to_le_bytes());
        records.extend_from_slice(&(20 + i as u16).to_le_bytes());
        records.extend_from_slice(&(30 + i as u16).to_le_bytes());
        records.push(40 + i as u8);
    }
    let mut cg = vec![0u8; 32];
    cg[8] = 10;
    cg[24] = 17;
    let cg = push(&mut f, raw_block(b"##CG", &[0, channels[0], 0, 0, 0, 0], &cg));
    let dt = push(&mut f, raw_block(b"##DT", &[], &records));
    let dg = push(&mut f, raw_block(b"##DG", &[0, cg, dt, 0], &[0; 8]));
    let hd = raw_block(b"##HD", &[dg, 0, 0, 0, 0, 0], &[0; 32]);
    f[64..168].copy_from_slice(&hd);
    Built { bytes: f, channels }
}

fn range_index(bytes: &[u8]) -> Result<MdfIndex, MdfError> {
    MdfIndex::from_range_reader(&mut SliceRangeReader::new(bytes.to_vec()), bytes.len() as u64)
}

#[test]
fn members_follow_their_structure() -> Result<(), MdfError> {
    let bytes = build().bytes;
    let path = tmp("structures.mf4");
    std::fs::write(&path, &bytes)?;
    let mdf = Mdf::from_file(&path)?;
    assert_eq!(mdf.channel_names()?, NAMES);
    let expected = |f: fn(u32) -> u32| (0..10).map(|i| f64::from(f(i))).collect::<Vec<_>>();
    assert_eq!(mdf.values("ID", None)?, expected(|i| 1000 + i));
    assert_eq!(mdf.values("Flag", None)?, expected(|i| i % 2));
    assert_eq!(mdf.values("A", None)?, expected(|i| 20 + i));
    assert_eq!(mdf.values("B", None)?, expected(|i| 30 + i));
    assert_eq!(mdf.values("After", None)?, expected(|i| 40 + i));
    let inner = mdf.read("Inner", None)?;
    assert_eq!(inner.values[1], Some(DecodedValue::ByteArray(vec![21, 0, 31, 0])));

    let layout = mdf.file_layout()?;
    assert_eq!(layout.blocks.iter().filter(|b| b.block_type == "##CN").count(), 8);

    let mut remote = range_index(&bytes)?;
    remote.set_source(path.as_str());
    for index in [MdfIndex::from_file(&path)?, remote] {
        assert_eq!(index.channel_names()?, NAMES);
        for name in NAMES {
            assert_eq!(index.read(name, None)?.values, mdf.read(name, None)?.values, "{name}");
        }
    }

    let (cut, merged) = (tmp("structures_cut.mf4"), tmp("structures_merged.mf4"));
    cut_mdf_by_time(&path, &cut, 2.0, 4.0)?;
    merge_files(&merged, &path, &path)?;
    for name in &NAMES[1..] {
        let all = mdf.read(name, None)?.values;
        assert_eq!(Mdf::from_file(&cut)?.read(name, None)?.values, all[2..5], "{name}");
        let twice = [all.clone(), all].concat();
        assert_eq!(Mdf::from_file(&merged)?.read(name, None)?.values, twice, "{name}");
    }
    Ok(())
}

#[test]
fn broken_compositions() -> Result<(), MdfError> {
    let Built { bytes, channels } = build();
    // A composition that leads nowhere leaves the structure as one channel.
    for target in [bytes.len() as u64 - 8, u64::MAX, 64] {
        let mut bytes = bytes.clone();
        put_u64(&mut bytes, channels[1] as usize + 32, target);
        assert_eq!(
            Mdf::from_bytes(bytes.clone())?.channel_names()?,
            ["Time", "Frame", "After"]
        );
        assert_eq!(range_index(&bytes)?.channel_names()?, ["Time", "Frame", "After"]);
    }
    // One that contains itself is an error, and so is a cycle of members.
    for (at, target) in [(channels[4] + 32, channels[1]), (channels[6] + 24, channels[5])] {
        let mut bytes = bytes.clone();
        put_u64(&mut bytes, at as usize, target);
        for error in [Mdf::from_bytes(bytes.clone()).err(), range_index(&bytes).err()] {
            assert!(matches!(error, Some(MdfError::BlockLinkError(_))), "{error:?}");
        }
    }
    Ok(())
}
