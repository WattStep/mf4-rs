//! Write speed: `cargo bench --bench write`.

use mf4_rs::DataType;
use mf4_rs::DecodedValue;
use mf4_rs::MdfError;
use mf4_rs::writer::{ColumnData, MdfWriter};

fn temp_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("mf4rs_wbench_{}.mf4", name))
}

fn cleanup(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
}

fn setup_f64_writer(path: &std::path::Path) -> Result<(MdfWriter, String), MdfError> {
    let mut w = MdfWriter::new(path.to_str().unwrap())?;
    w.init_mdf_file()?;
    let cg = w.add_channel_group_with(None, |_| {})?;
    let t = w.add_channel_with(&cg, None, |ch| {
        ch.data_type = DataType::FloatLE;
        ch.name = Some("Time".into());
        ch.bit_count = 64;
    })?;
    w.set_time_channel(&t)?;
    let a = w.add_channel_with(&cg, Some(&t), |ch| {
        ch.data_type = DataType::FloatLE;
        ch.name = Some("A".into());
        ch.bit_count = 64;
    })?;
    let b = w.add_channel_with(&cg, Some(&a), |ch| {
        ch.data_type = DataType::FloatLE;
        ch.name = Some("B".into());
        ch.bit_count = 64;
    })?;
    w.add_channel_with(&cg, Some(&b), |ch| {
        ch.data_type = DataType::FloatLE;
        ch.name = Some("C".into());
        ch.bit_count = 64;
    })?;
    w.start_data_block_for_cg(&cg, 0)?;
    Ok((w, cg))
}

fn setup_u64_writer(path: &std::path::Path) -> Result<(MdfWriter, String), MdfError> {
    let mut w = MdfWriter::new(path.to_str().unwrap())?;
    w.init_mdf_file()?;
    let cg = w.add_channel_group_with(None, |_| {})?;
    let t = w.add_channel_with(&cg, None, |ch| {
        ch.data_type = DataType::UnsignedIntegerLE;
        ch.name = Some("Time".into());
        ch.bit_count = 64;
    })?;
    w.set_time_channel(&t)?;
    let a = w.add_channel_with(&cg, Some(&t), |ch| {
        ch.data_type = DataType::UnsignedIntegerLE;
        ch.name = Some("A".into());
        ch.bit_count = 64;
    })?;
    let b = w.add_channel_with(&cg, Some(&a), |ch| {
        ch.data_type = DataType::UnsignedIntegerLE;
        ch.name = Some("B".into());
        ch.bit_count = 64;
    })?;
    w.add_channel_with(&cg, Some(&b), |ch| {
        ch.data_type = DataType::UnsignedIntegerLE;
        ch.name = Some("C".into());
        ch.bit_count = 64;
    })?;
    w.start_data_block_for_cg(&cg, 0)?;
    Ok((w, cg))
}

fn bench_write_record_f64_100k() -> Result<(), MdfError> {
    let n = 100_000usize;
    let iterations = 5;
    let mut times = Vec::new();

    for _ in 0..iterations {
        let path = temp_path("wr_f64_100k");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;

        let start = std::time::Instant::now();
        for i in 0..n {
            let v = i as f64 * 0.001;
            w.write_record(
                &cg,
                &[
                    DecodedValue::Float(v),
                    DecodedValue::Float(v * 2.0),
                    DecodedValue::Float(v * 3.0),
                    DecodedValue::Float(v * 4.0),
                ],
            )?;
        }
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32; // 4 channels * 8 bytes each
    eprintln!(
        "bench_write_record_f64_100k: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_record_f64_1m() -> Result<(), MdfError> {
    let n = 1_000_000usize;
    let iterations = 3;
    let mut times = Vec::new();

    for _ in 0..iterations {
        let path = temp_path("wr_f64_1m");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;

        let start = std::time::Instant::now();
        for i in 0..n {
            let v = i as f64 * 0.001;
            w.write_record(
                &cg,
                &[
                    DecodedValue::Float(v),
                    DecodedValue::Float(v * 2.0),
                    DecodedValue::Float(v * 3.0),
                    DecodedValue::Float(v * 4.0),
                ],
            )?;
        }
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_record_f64_1m: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_records_batch_f64_100k() -> Result<(), MdfError> {
    let n = 100_000usize;
    let iterations = 5;
    let mut times = Vec::new();

    // Pre-build records
    let records: Vec<Vec<DecodedValue>> = (0..n)
        .map(|i| {
            let v = i as f64 * 0.001;
            vec![
                DecodedValue::Float(v),
                DecodedValue::Float(v * 2.0),
                DecodedValue::Float(v * 3.0),
                DecodedValue::Float(v * 4.0),
            ]
        })
        .collect();
    let record_refs: Vec<&[DecodedValue]> = records.iter().map(|r| r.as_slice()).collect();

    for _ in 0..iterations {
        let path = temp_path("wr_batch_f64_100k");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;

        let start = std::time::Instant::now();
        w.write_records(&cg, record_refs.iter().copied())?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_records_batch_f64_100k: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_records_batch_f64_1m() -> Result<(), MdfError> {
    let n = 1_000_000usize;
    let iterations = 3;
    let mut times = Vec::new();

    let records: Vec<Vec<DecodedValue>> = (0..n)
        .map(|i| {
            let v = i as f64 * 0.001;
            vec![
                DecodedValue::Float(v),
                DecodedValue::Float(v * 2.0),
                DecodedValue::Float(v * 3.0),
                DecodedValue::Float(v * 4.0),
            ]
        })
        .collect();
    let record_refs: Vec<&[DecodedValue]> = records.iter().map(|r| r.as_slice()).collect();

    for _ in 0..iterations {
        let path = temp_path("wr_batch_f64_1m");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;

        let start = std::time::Instant::now();
        w.write_records(&cg, record_refs.iter().copied())?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_records_batch_f64_1m: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_records_u64_100k() -> Result<(), MdfError> {
    let n = 100_000usize;
    let iterations = 5;
    let mut times = Vec::new();

    let records: Vec<Vec<u64>> = (0..n)
        .map(|i| vec![i as u64, i as u64 * 2, i as u64 * 3, i as u64 * 4])
        .collect();
    let record_refs: Vec<&[u64]> = records.iter().map(|r| r.as_slice()).collect();

    for _ in 0..iterations {
        let path = temp_path("wr_u64_100k");
        cleanup(&path);
        let (mut w, cg) = setup_u64_writer(&path)?;

        let start = std::time::Instant::now();
        w.write_records_u64(&cg, record_refs.iter().copied())?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_records_u64_100k: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_records_u64_1m() -> Result<(), MdfError> {
    let n = 1_000_000usize;
    let iterations = 3;
    let mut times = Vec::new();

    let records: Vec<Vec<u64>> = (0..n)
        .map(|i| vec![i as u64, i as u64 * 2, i as u64 * 3, i as u64 * 4])
        .collect();
    let record_refs: Vec<&[u64]> = records.iter().map(|r| r.as_slice()).collect();

    for _ in 0..iterations {
        let path = temp_path("wr_u64_1m");
        cleanup(&path);
        let (mut w, cg) = setup_u64_writer(&path)?;

        let start = std::time::Instant::now();
        w.write_records_u64(&cg, record_refs.iter().copied())?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_records_u64_1m: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_records_f64_100k() -> Result<(), MdfError> {
    let n = 100_000usize;
    let iterations = 5;
    let mut times = Vec::new();

    let records: Vec<Vec<f64>> = (0..n)
        .map(|i| {
            let v = i as f64 * 0.001;
            vec![v, v * 2.0, v * 3.0, v * 4.0]
        })
        .collect();
    let record_refs: Vec<&[f64]> = records.iter().map(|r| r.as_slice()).collect();

    for _ in 0..iterations {
        let path = temp_path("wr_f64fast_100k");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;

        let start = std::time::Instant::now();
        w.write_records_f64(&cg, record_refs.iter().copied())?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_records_f64_100k: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_records_f64_1m() -> Result<(), MdfError> {
    let n = 1_000_000usize;
    let iterations = 3;
    let mut times = Vec::new();

    let records: Vec<Vec<f64>> = (0..n)
        .map(|i| {
            let v = i as f64 * 0.001;
            vec![v, v * 2.0, v * 3.0, v * 4.0]
        })
        .collect();
    let record_refs: Vec<&[f64]> = records.iter().map(|r| r.as_slice()).collect();

    for _ in 0..iterations {
        let path = temp_path("wr_f64fast_1m");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;

        let start = std::time::Instant::now();
        w.write_records_f64(&cg, record_refs.iter().copied())?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_records_f64_1m: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_columns_f64_100k() -> Result<(), MdfError> {
    let n = 100_000usize;
    let iterations = 5;
    let mut times = Vec::new();

    let col0: Vec<f64> = (0..n).map(|i| i as f64 * 0.001).collect();
    let col1: Vec<f64> = col0.iter().map(|v| v * 2.0).collect();
    let col2: Vec<f64> = col0.iter().map(|v| v * 3.0).collect();
    let col3: Vec<f64> = col0.iter().map(|v| v * 4.0).collect();

    for _ in 0..iterations {
        let path = temp_path("wr_col_f64_100k");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;

        let start = std::time::Instant::now();
        w.write_columns_f64(&cg, &[&col0, &col1, &col2, &col3])?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_columns_f64_100k: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_columns_f64_1m() -> Result<(), MdfError> {
    let n = 1_000_000usize;
    let iterations = 3;
    let mut times = Vec::new();

    let col0: Vec<f64> = (0..n).map(|i| i as f64 * 0.001).collect();
    let col1: Vec<f64> = col0.iter().map(|v| v * 2.0).collect();
    let col2: Vec<f64> = col0.iter().map(|v| v * 3.0).collect();
    let col3: Vec<f64> = col0.iter().map(|v| v * 4.0).collect();

    for _ in 0..iterations {
        let path = temp_path("wr_col_f64_1m");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;

        let start = std::time::Instant::now();
        w.write_columns_f64(&cg, &[&col0, &col1, &col2, &col3])?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_columns_f64_1m: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

fn bench_write_columns_mixed_1m() -> Result<(), MdfError> {
    let n = 1_000_000usize;
    let iterations = 3;
    let mut times = Vec::new();

    let col_u64: Vec<u64> = (0..n).map(|i| i as u64).collect();
    let col_f64: Vec<f64> = (0..n).map(|i| i as f64 * 0.1).collect();
    let col_i64: Vec<i64> = (0..n).map(|i| -(i as i64)).collect();
    let col_u64_2: Vec<u64> = (0..n).map(|i| i as u64 * 1000).collect();

    // Need a writer with mixed types
    for _ in 0..iterations {
        let path = temp_path("wr_col_mixed_1m");
        cleanup(&path);
        let mut w = MdfWriter::new(path.to_str().unwrap())?;
        w.init_mdf_file()?;
        let cg = w.add_channel_group_with(None, |_| {})?;
        let ch1 = w.add_channel_with(&cg, None, |ch| {
            ch.data_type = DataType::UnsignedIntegerLE;
            ch.name = Some("counter".into());
            ch.bit_count = 64;
        })?;
        let ch2 = w.add_channel_with(&cg, Some(&ch1), |ch| {
            ch.data_type = DataType::FloatLE;
            ch.name = Some("measurement".into());
            ch.bit_count = 64;
        })?;
        let ch3 = w.add_channel_with(&cg, Some(&ch2), |ch| {
            ch.data_type = DataType::SignedIntegerLE;
            ch.name = Some("offset".into());
            ch.bit_count = 64;
        })?;
        w.add_channel_with(&cg, Some(&ch3), |ch| {
            ch.data_type = DataType::UnsignedIntegerLE;
            ch.name = Some("flags".into());
            ch.bit_count = 64;
        })?;
        w.start_data_block_for_cg(&cg, 0)?;

        let start = std::time::Instant::now();
        w.write_columns(
            &cg,
            &[
                ColumnData::U64(&col_u64),
                ColumnData::F64(&col_f64),
                ColumnData::I64(&col_i64),
                ColumnData::U64(&col_u64_2),
            ],
        )?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        let elapsed = start.elapsed();
        times.push(elapsed);
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    let bytes = n * 32;
    eprintln!(
        "bench_write_columns_mixed_1m: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        bytes as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

/// Benchmark: chunked columnar writes vs single-shot,
/// using the same total data (1M records).
fn bench_chunked_vs_single_1m() -> Result<(), MdfError> {
    let n = 1_000_000usize;
    let iterations = 3;

    let col0: Vec<f64> = (0..n).map(|i| i as f64 * 0.001).collect();
    let col1: Vec<f64> = col0.iter().map(|v| v * 2.0).collect();
    let col2: Vec<f64> = col0.iter().map(|v| v * 3.0).collect();
    let col3: Vec<f64> = col0.iter().map(|v| v * 4.0).collect();
    let bytes = n * 32;

    // Single-shot
    let mut times_single = Vec::new();
    for _ in 0..iterations {
        let path = temp_path("bench_single_1m");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;
        let start = std::time::Instant::now();
        w.write_columns_f64(&cg, &[&col0, &col1, &col2, &col3])?;
        w.finish_data_block(&cg)?;
        w.finalize()?;
        times_single.push(start.elapsed());
        cleanup(&path);
    }
    times_single.sort();
    let med_single = times_single[iterations / 2];

    // Chunked: 10K records per call
    let mut times_10k = Vec::new();
    for _ in 0..iterations {
        let path = temp_path("bench_chunk10k_1m");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;
        let start = std::time::Instant::now();
        for s in (0..n).step_by(10_000) {
            let e = (s + 10_000).min(n);
            w.write_columns_f64(&cg, &[&col0[s..e], &col1[s..e], &col2[s..e], &col3[s..e]])?;
        }
        w.finish_data_block(&cg)?;
        w.finalize()?;
        times_10k.push(start.elapsed());
        cleanup(&path);
    }
    times_10k.sort();
    let med_10k = times_10k[iterations / 2];

    // Chunked: 100K records per call
    let mut times_100k = Vec::new();
    for _ in 0..iterations {
        let path = temp_path("bench_chunk100k_1m");
        cleanup(&path);
        let (mut w, cg) = setup_f64_writer(&path)?;
        let start = std::time::Instant::now();
        for s in (0..n).step_by(100_000) {
            let e = (s + 100_000).min(n);
            w.write_columns_f64(&cg, &[&col0[s..e], &col1[s..e], &col2[s..e], &col3[s..e]])?;
        }
        w.finish_data_block(&cg)?;
        w.finalize()?;
        times_100k.push(start.elapsed());
        cleanup(&path);
    }
    times_100k.sort();
    let med_100k = times_100k[iterations / 2];

    eprintln!("bench_chunked_vs_single_1m (4 x f64, 1M records):");
    eprintln!(
        "  single call:      {:.4}s ({:.0} MB/s)",
        med_single.as_secs_f64(),
        bytes as f64 / med_single.as_secs_f64() / 1_048_576.0,
    );
    eprintln!(
        "  10K-row chunks:   {:.4}s ({:.0} MB/s)  overhead: {:.0}%",
        med_10k.as_secs_f64(),
        bytes as f64 / med_10k.as_secs_f64() / 1_048_576.0,
        (med_10k.as_secs_f64() / med_single.as_secs_f64() - 1.0) * 100.0,
    );
    eprintln!(
        "  100K-row chunks:  {:.4}s ({:.0} MB/s)  overhead: {:.0}%",
        med_100k.as_secs_f64(),
        bytes as f64 / med_100k.as_secs_f64() / 1_048_576.0,
        (med_100k.as_secs_f64() / med_single.as_secs_f64() - 1.0) * 100.0,
    );

    Ok(())
}

/// A text of about 100 bytes per record.
fn bench_write_text(n: usize) -> Result<(), MdfError> {
    let iterations = 5;
    let mut times = Vec::new();
    let text = "0123456789".repeat(10);

    for _ in 0..iterations {
        let path = temp_path("wr_text");
        cleanup(&path);
        let mut w = MdfWriter::new(path.to_str().unwrap())?;
        w.init_mdf_file()?;
        let g = w.add_channel_group(Some("G"))?;
        w.add_time_channel(&g, "Time")?;
        w.add_string_channel(&g, "Text")?;
        w.start_data_block(&g)?;
        let mut record = [DecodedValue::Float(0.0), DecodedValue::String(text.clone())];
        let start = std::time::Instant::now();
        for i in 0..n {
            record[0] = DecodedValue::Float(i as f64 * 0.001);
            w.write_record(&g, &record)?;
        }
        w.finalize()?;
        times.push(start.elapsed());
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    eprintln!(
        "bench_write_text_{}k: median={:.4}s ({:.1}M records/s, {:.0} MB/s)",
        n / 1000,
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
        (n * 120) as f64 / median.as_secs_f64() / 1_048_576.0,
    );
    Ok(())
}

/// Two groups that take turns record by record: every record starts a block.
fn bench_alternating_groups_400k() -> Result<(), MdfError> {
    let n = 400_000usize;
    let iterations = 5;
    let mut times = Vec::new();

    for _ in 0..iterations {
        let path = temp_path("wr_alternating");
        cleanup(&path);
        let mut w = MdfWriter::new(path.to_str().unwrap())?;
        w.init_mdf_file()?;
        let mut groups = Vec::new();
        for name in ["A", "B"] {
            let g = w.add_channel_group(Some(name))?;
            w.add_time_channel(&g, "Time")?;
            w.add_float_channel(&g, "V")?;
            groups.push(g);
        }
        for g in &groups {
            w.start_data_block(g)?;
        }
        let start = std::time::Instant::now();
        for i in 0..n {
            let v = i as f64 * 0.001;
            w.write_record(&groups[i % 2], &[DecodedValue::Float(v), DecodedValue::Float(v * 2.0)])?;
        }
        w.finalize()?;
        times.push(start.elapsed());
        cleanup(&path);
    }

    times.sort();
    let median = times[iterations / 2];
    eprintln!(
        "bench_alternating_groups_400k: median={:.4}s ({:.1}M records/s)",
        median.as_secs_f64(),
        n as f64 / median.as_secs_f64() / 1_000_000.0,
    );
    Ok(())
}

/// Numbers as a recorder has them (time, a noisy sine, a counter, a status) and
/// a text, with and without compression.
fn bench_compression(compress: bool) -> Result<(), MdfError> {
    let path = temp_path("wr_compressed");
    let report = |name: &str, bytes: usize, times: &mut Vec<std::time::Duration>, size: u64| {
        times.sort();
        eprintln!(
            "bench_compression {name}, {}: median={:.4}s ({:.0} MB/s), file {:.1} MB of {:.1} MB",
            if compress { "on" } else { "off" },
            times[times.len() / 2].as_secs_f64(),
            bytes as f64 / times[times.len() / 2].as_secs_f64() / 1_048_576.0,
            size as f64 / 1_048_576.0,
            bytes as f64 / 1_048_576.0,
        );
    };

    let n = 4_000_000usize;
    let time: Vec<f64> = (0..n).map(|i| i as f64 * 0.001).collect();
    let mut seed = 1u64;
    let sine: Vec<f64> = (time.iter())
        .map(|t| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            // As a 16-bit converter delivers it.
            ((t.sin() * 20_000.0) + (seed >> 60) as f64).round() * 0.01
        })
        .collect();
    let counter: Vec<u64> = (0..n as u64).collect();
    let status: Vec<u64> = (0..n as u64).map(|i| i / 10_000 % 4).collect();
    let (mut times, mut size) = (Vec::new(), 0);
    for _ in 0..3 {
        cleanup(&path);
        let mut w = MdfWriter::new(path.to_str().unwrap())?;
        w.set_compression(compress)?;
        w.init_mdf_file()?;
        let g = w.add_channel_group(Some("G"))?;
        w.add_time_channel(&g, "Time")?;
        w.add_float_channel(&g, "Sine")?;
        w.add_int_channel(&g, "Counter")?;
        w.add_int_channel(&g, "Status")?;
        w.start_data_block(&g)?;
        let start = std::time::Instant::now();
        for rows in (0..n).step_by(10_000).map(|i| i..i + 10_000) {
            w.write_columns(
                &g,
                &[
                    ColumnData::F64(&time[rows.clone()]),
                    ColumnData::F64(&sine[rows.clone()]),
                    ColumnData::U64(&counter[rows.clone()]),
                    ColumnData::U64(&status[rows]),
                ],
            )?;
        }
        w.finalize()?;
        times.push(start.elapsed());
        size = std::fs::metadata(&path)?.len();
    }
    report("numbers", n * 32, &mut times, size);

    let n = 1_000_000usize;
    let texts: Vec<String> = (0..1000)
        .map(|i| {
            format!(
                "sensor {i} reports state {} at step {}",
                ["ok", "warm", "hot"][i % 3],
                i * 7919
            )
        })
        .collect();
    let (mut times, mut bytes) = (Vec::new(), 0);
    for _ in 0..3 {
        cleanup(&path);
        let mut w = MdfWriter::new(path.to_str().unwrap())?;
        w.set_compression(compress)?;
        w.init_mdf_file()?;
        let g = w.add_channel_group(Some("G"))?;
        w.add_time_channel(&g, "Time")?;
        w.add_string_channel(&g, "Text")?;
        w.start_data_block(&g)?;
        bytes = 0;
        let start = std::time::Instant::now();
        for i in 0..n {
            let text = &texts[i * 31 % texts.len()];
            bytes += 20 + text.len();
            let record = [
                DecodedValue::Float(i as f64 * 0.001),
                DecodedValue::String(text.clone()),
            ];
            w.write_record(&g, &record)?;
        }
        w.finalize()?;
        times.push(start.elapsed());
        size = std::fs::metadata(&path)?.len();
    }
    report("text", bytes, &mut times, size);
    cleanup(&path);
    Ok(())
}

fn main() -> Result<(), MdfError> {
    bench_write_record_f64_100k()?;
    bench_write_record_f64_1m()?;
    bench_write_records_batch_f64_100k()?;
    bench_write_records_batch_f64_1m()?;
    bench_write_records_u64_100k()?;
    bench_write_records_u64_1m()?;
    bench_write_records_f64_100k()?;
    bench_write_records_f64_1m()?;
    bench_write_columns_f64_100k()?;
    bench_write_columns_f64_1m()?;
    bench_write_columns_mixed_1m()?;
    bench_alternating_groups_400k()?;
    bench_write_text(10_000)?;
    bench_write_text(1_000_000)?;
    bench_chunked_vs_single_1m()?;
    bench_compression(false)?;
    bench_compression(true)?;
    Ok(())
}
