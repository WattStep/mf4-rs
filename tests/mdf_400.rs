//! MDF 4.00 files are read by every reader; MDF 3 files are refused.
//! (`tests/test_asammdf_interop.py` reads 4.00 files written by asammdf.)

mod common;

use common::tmp;
use mf4_rs::column::to_column_oriented_bytes;
use mf4_rs::{
    ColumnOptions, DecodedValue, FileLayout, Mdf, MdfError, MdfIndex, MdfWriter, cut_mdf_by_time, merge_files,
};

/// A small file whose identification block claims `version`.
fn write(name: &str, version: &str) -> Result<String, MdfError> {
    let path = tmp(name);
    let mut w = MdfWriter::new(&path)?;
    w.init_mdf_file()?;
    let cg = w.add_channel_group(Some("Engine"))?;
    w.add_time_channel(&cg, "Time")?;
    let speed = w.add_int_channel(&cg, "Speed")?;
    w.add_linear_conversion(&speed, 1.0, 0.5)?;
    w.start_data_block(&cg)?;
    for i in 0..10u64 {
        w.write_record(&cg, &[DecodedValue::Float(i as f64), DecodedValue::UnsignedInteger(i)])?;
    }
    w.finish_data_block(&cg)?;
    w.finalize()?;
    let mut bytes = std::fs::read(&path)?;
    let number: u16 = version.replace('.', "").parse().unwrap();
    bytes[8..16].copy_from_slice(format!("{version:<8}").as_bytes());
    bytes[28..30].copy_from_slice(&number.to_le_bytes());
    std::fs::write(&path, bytes)?;
    Ok(path)
}

#[test]
fn every_reader_accepts_4_00() -> Result<(), MdfError> {
    let path = write("v400.mf4", "4.00")?;
    let expected: Vec<f64> = (0..10).map(|i| 1.0 + 0.5 * f64::from(i)).collect();
    assert_eq!(Mdf::from_file(&path)?.values("Speed", None)?, expected);
    assert_eq!(MdfIndex::from_file(&path)?.values("Speed", None)?, expected);
    assert!(FileLayout::from_file(&path).is_ok());

    let (columns, _) = to_column_oriented_bytes(&std::fs::read(&path)?, &ColumnOptions::default())?;
    assert_eq!(Mdf::from_bytes(columns)?.values("Speed", None)?, expected);

    let (cut, merged) = (tmp("v400_cut.mf4"), tmp("v400_merged.mf4"));
    cut_mdf_by_time(&path, &cut, 2.0, 4.0)?;
    assert_eq!(Mdf::from_file(&cut)?.values("Speed", None)?, &expected[2..5]);
    merge_files(&merged, &path, &path)?;
    assert_eq!(Mdf::from_file(&merged)?.values("Speed", None)?.len(), 20);
    Ok(())
}

#[test]
fn mdf_3_is_refused() -> Result<(), MdfError> {
    let path = write("v330.mf4", "3.30")?;
    for error in [Mdf::from_file(&path).err(), MdfIndex::from_file(&path).err()] {
        let error = error.expect("MDF 3 was accepted");
        assert!(matches!(error, MdfError::FileVersioningError(_)), "{error}");
        assert!(error.to_string().contains("\"4.00\" or later, found 3.30"), "{error}");
    }
    Ok(())
}
