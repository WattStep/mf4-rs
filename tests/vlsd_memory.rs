//! Reading a VLSD channel record by record must not hold one entry per
//! record in memory: `RawChannel::records()` is lazy, and `cut_mdf_by_time`
//! resolves each record's payload as it copies the record.
//!
//! (`cut` buffers the output's ##SD stream by design; the budget below allows
//! for that buffer.)
//!
//! Writing variable-length values must not hold them all in memory either, nor
//! may a writer that is faster than the compression.
//!
//! A counting global allocator measures the peak heap growth of each call. The
//! tests take turns, so nothing else allocates concurrently.

#![allow(unsafe_code)] // the counting allocator

mod common;

use common::tmp;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use mf4_rs::DataType;
use mf4_rs::MdfError;
use mf4_rs::MdfWriter;
use mf4_rs::parsing::mdf_file::MdfFile;
use mf4_rs::{ColumnData, DecodedValue, Mdf};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(now, Ordering::SeqCst);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

static TURN: Mutex<()> = Mutex::new(());

/// Run `f` and return its result with the peak heap growth it caused.
fn peak_growth<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = CURRENT.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    let result = f();
    (result, PEAK.load(Ordering::SeqCst) - base)
}

const RECORDS: usize = 300_000;

/// `Time` + a UTF-8 VLSD `Msg` channel over `RECORDS` records.
fn vlsd_file(path: &str) {
    let mut w = MdfWriter::new(path).unwrap();
    w.init_mdf_file().unwrap();
    let cg = w.add_channel_group_with(None, |_| {}).unwrap();
    let t = w
        .add_channel_with(&cg, None, |c| {
            c.data_type = DataType::FloatLE;
            c.bit_count = 64;
            c.name = Some("Time".into());
        })
        .unwrap();
    w.set_time_channel(&t).unwrap();
    let vlsd = w
        .add_channel_with(&cg, Some(&t), |c| {
            c.data_type = DataType::StringUtf8;
            c.bit_count = 64;
            c.channel_type = 1;
            c.data = 1;
            c.name = Some("Msg".into());
        })
        .unwrap();
    w.start_data_block_for_cg_raw(&cg, 0, 16, 0).unwrap();
    w.start_signal_data_block(&vlsd).unwrap();
    let mut offset = 0u64;
    for i in 0..RECORDS {
        let payload = format!("m{}", i % 10);
        let mut r = Vec::with_capacity(16);
        r.extend_from_slice(&(i as f64).to_le_bytes());
        r.extend_from_slice(&offset.to_le_bytes());
        w.write_raw_record(&cg, &r).unwrap();
        w.write_signal_data(&vlsd, payload.as_bytes()).unwrap();
        offset += 4 + payload.len() as u64;
    }
    w.finish_signal_data_block(&vlsd).unwrap();
    w.finish_data_block(&cg).unwrap();
    w.finalize().unwrap();
}

#[test]
fn vlsd_record_reads_do_not_hold_every_record_in_memory() -> Result<(), MdfError> {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let path = tmp("vlsd_memory.mf4");
    vlsd_file(&path);
    // One `Result<&[u8], MdfError>` per record would be ~56 bytes each.
    let per_record_list = RECORDS * 40;

    let file = MdfFile::parse_from_file(&path)?;
    let dg = &file.data_groups[0];
    let cg = &dg.channel_groups[0];
    let (first, growth) = peak_growth(|| {
        let mut records = cg.raw_channels[1].records(dg, cg, file.bytes()).unwrap();
        records.next().map(|r| r.map(<[u8]>::to_vec))
    });
    assert_eq!(first.unwrap()?, b"m0".to_vec());
    eprintln!("records() + next(): peak heap growth {growth} bytes");
    assert!(
        growth < per_record_list / 10,
        "records() + next() grew the heap by {growth} bytes for {RECORDS} records"
    );

    let (count, growth) = peak_growth(|| cg.raw_channels[1].records(dg, cg, file.bytes()).unwrap().count());
    assert_eq!(count, RECORDS);
    eprintln!("records() iterated: peak heap growth {growth} bytes");
    assert!(
        growth < per_record_list / 10,
        "iterating records() grew the heap by {growth} bytes"
    );

    let out = tmp("vlsd_memory_cut.mf4");
    let (cut, growth) = peak_growth(|| mf4_rs::cut_mdf_by_time(&path, &out, 0.0, RECORDS as f64));
    cut?;
    eprintln!("cut_mdf_by_time: peak heap growth {growth} bytes");
    // `cut` keeps the output's whole ##SD stream in memory until the records
    // are copied (by design, so the ##DT block stays contiguous):
    // allow that buffer (with Vec growth slack) plus the 1 MiB file buffer,
    // but not a per-record list on the reading side as well.
    let sd_stream: usize = (0..RECORDS).map(|i| 4 + format!("m{}", i % 10).len()).sum();
    let budget = 3 * sd_stream + (2 << 20);
    assert!(
        growth < budget && growth < per_record_list,
        "cut_mdf_by_time grew the heap by {growth} bytes for {RECORDS} records (budget {budget})"
    );
    let values = Mdf::from_file(&out)?.read("Msg", None)?.values;
    assert_eq!(values.len(), RECORDS);
    assert_eq!(
        values[RECORDS - 1],
        Some(DecodedValue::String(format!("m{}", (RECORDS - 1) % 10)))
    );
    Ok(())
}

#[test]
fn a_long_text_recording_does_not_grow_the_writer() {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let text = "x".repeat(1000);
    // Three groups with two texts each, and one whose values the caller writes.
    let write = |rows: usize| {
        let mut w = MdfWriter::new(&tmp("text_growth.mf4")).unwrap();
        w.init_mdf_file().unwrap();
        let groups = [0; 3].map(|_| {
            let g = w.add_channel_group(None).unwrap();
            w.add_string_channel(&g, "a").unwrap();
            w.add_string_channel(&g, "b").unwrap();
            g
        });
        let raw = w.add_channel_group(None).unwrap();
        let c = w.add_string_channel(&raw, "c").unwrap();
        groups.iter().for_each(|g| w.start_data_block(g).unwrap());
        w.start_data_block_for_cg_raw(&raw, 0, 8, 0).unwrap();
        w.start_signal_data_block(&c).unwrap();
        let record = [0; 2].map(|_| DecodedValue::String(text.clone()));
        // Taking turns costs a block each time, whose address is kept.
        for turn in 0..rows / 100 {
            for g in &groups {
                (0..100).for_each(|_| w.write_record(g, &record).unwrap());
            }
            for i in 0..100 {
                w.write_signal_data(&c, text.as_bytes()).unwrap();
                let offset = (turn * 100 + i) as u64 * 1004;
                w.write_raw_record(&raw, &offset.to_le_bytes()).unwrap();
            }
        }
        w.finalize().unwrap();
    };
    let ((), short) = peak_growth(|| write(2_000));
    let ((), long) = peak_growth(|| write(16_000));
    eprintln!("writing 14 MB / 112 MB of text: peak heap growth {short} / {long} bytes");
    assert!(long < 12 << 20, "writing 112 MB of text grew the heap by {long} bytes");
}

#[test]
fn a_long_compressed_recording_does_not_grow_the_writer() {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let rows = 1 << 17;
    let mut seed = 1u64;
    // Slow to compress, and written much faster than that.
    let noise: Vec<u64> = (0..rows)
        .map(|_| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed >> 40
        })
        .collect();
    let write = |megabytes: usize| {
        let mut w = MdfWriter::new(&tmp("compressed_growth.mf4")).unwrap();
        w.set_compression(true).unwrap();
        w.init_mdf_file().unwrap();
        let g = w.add_channel_group(None).unwrap();
        w.add_int_channel(&g, "v").unwrap();
        w.start_data_block(&g).unwrap();
        for _ in 0..megabytes {
            w.write_columns(&g, &[ColumnData::U64(&noise)]).unwrap();
        }
        w.finalize().unwrap();
    };
    let ((), short) = peak_growth(|| write(60));
    let ((), long) = peak_growth(|| write(180));
    eprintln!("compressing 60 MB / 180 MB: peak heap growth {short} / {long} bytes");
    assert!(long < 72 << 20, "writing 180 MB grew the heap by {long} bytes");
}
