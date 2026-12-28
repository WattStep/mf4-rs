//! Several channels of one group decoded in a single pass over its records.
//! For compressed data: inflating costs more than decoding, and every channel
//! needs all blocks of its group.

use std::sync::{Mutex, PoisonError};

use crate::error::MdfError;
use crate::parallel;
use crate::parsing::record_decoder::RecordDecoder;
use crate::value::DecodedValue;

/// Record bytes decoded at once: runs shorter than half of this are collected
/// first, so that starting threads is worth it.
const DECODED_AT_ONCE: usize = 4 << 20;

/// What a pass collects for one channel.
pub(crate) enum Column {
    Values(Vec<Option<DecodedValue>>),
    /// The time axis.
    Times(Vec<f64>),
    /// Where the entries of a VLSD channel start (`None`: invalid sample).
    Offsets(Vec<Option<u64>>),
}

impl Column {
    /// An empty column of `values`, for `records` records.
    pub(crate) fn values(records: u64) -> Self {
        Column::Values(Vec::with_capacity(capacity(records)))
    }

    pub(crate) fn times(records: u64) -> Self {
        Column::Times(Vec::with_capacity(capacity(records)))
    }

    pub(crate) fn offsets(records: u64) -> Self {
        Column::Offsets(Vec::with_capacity(capacity(records)))
    }

    fn decode(&mut self, decoder: &RecordDecoder<'_>, run: &[u8], record_size: usize) -> Result<(), MdfError> {
        match self {
            Column::Values(out) => decoder.decode_run(run, out),
            Column::Times(out) => decoder.decode_run(run, out),
            Column::Offsets(out) => {
                for record in run.chunks_exact(record_size) {
                    out.push(decoder.entry_offset(record)?);
                }
                Ok(())
            }
        }
    }
}

/// The count comes from sizes a file states, which may be wrong.
fn capacity(records: u64) -> usize {
    records.min(1 << 24) as usize
}

/// Fill `columns`, each with its decoder, from the runs of whole records that
/// `for_each_run` passes on. `records` tells whether several cores pay off.
pub(crate) fn decode(
    columns: Vec<(&RecordDecoder<'_>, Column)>,
    record_size: usize,
    records: u64,
    for_each_run: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<(), MdfError>) -> Result<(), MdfError>,
) -> Result<Vec<Column>, MdfError> {
    if record_size == 0 {
        return Err(MdfError::InvalidFile(
            "internal error: records without bytes".to_string(),
        ));
    }
    let count = columns.len();
    let columns: Vec<_> = columns.into_iter().map(|(d, c)| (d, Mutex::new(c))).collect();
    let decode = |run: &[u8]| {
        let samples = (run.len() / record_size).saturating_mul(count) as u64;
        parallel::map(count, samples, |i| {
            let (decoder, column) = &columns[i];
            let mut column = column.lock().unwrap_or_else(PoisonError::into_inner);
            column.decode(decoder, run, record_size)
        })
        .into_iter()
        .collect::<Result<(), _>>()
    };
    let collect = parallel::threads(records.saturating_mul(count as u64)) > 1;
    let mut collected: Vec<u8> = Vec::new();
    for_each_run(&mut |run| {
        if !collect || (collected.is_empty() && run.len() >= DECODED_AT_ONCE / 2) {
            return decode(run);
        }
        collected.extend_from_slice(run);
        if collected.len() >= DECODED_AT_ONCE {
            decode(&collected)?;
            collected.clear();
        }
        Ok(())
    })?;
    decode(&collected)?;
    Ok(columns
        .into_iter()
        .map(|(_, c)| c.into_inner().unwrap_or_else(PoisonError::into_inner))
        .collect())
}

/// Call `pass` for each group: `work[i]` is the number of samples of group `i`.
/// A large group uses all cores itself; small ones are done side by side.
pub(crate) fn for_groups(work: &[u64], pass: impl Fn(usize) + Sync) {
    let (large, small): (Vec<usize>, Vec<usize>) = (0..work.len()).partition(|&i| parallel::threads(work[i]) > 1);
    large.into_iter().for_each(&pass);
    let samples = small.iter().fold(0u64, |n, &i| n.saturating_add(work[i]));
    parallel::map(small.len(), samples, |k| pass(small[k]));
}

#[cfg(test)]
mod tests {
    use crate::blocks::common::BlockHeader;
    use crate::blocks::data_list_block::DataListBlock;
    use crate::blocks::dz_block::{counted, encode};
    use crate::{DecodedValue, Mdf, MdfError, MdfIndex, MdfWriter, ReadOptions};
    use std::io::Write;

    const RECORDS: u64 = 60_000;
    const NAMES: [&str; 5] = ["Time", "A", "B", "C", "Label"];

    /// A file with one group whose records are in blocks of `chunk` bytes,
    /// compressed, and more of them than the inflated blocks a thread keeps.
    fn compressed(chunk: usize) -> Result<Vec<u8>, MdfError> {
        let file = tempfile::NamedTempFile::new()?;
        let path = file.path().to_str().unwrap().to_string();
        let mut w = MdfWriter::new(&path)?;
        w.init_mdf_file()?;
        let cg = w.add_channel_group(Some("G"))?;
        w.add_time_channel(&cg, "Time")?;
        for name in ["A", "B", "C"] {
            w.add_float_channel(&cg, name)?;
        }
        w.add_string_channel(&cg, "Label")?;
        w.start_data_block(&cg)?;
        for i in 0..RECORDS {
            let mut record: Vec<_> = (0..4).map(|c| DecodedValue::Float((i * (c + 1)) as f64)).collect();
            record.push(DecodedValue::String(format!("text {i}")));
            w.write_record(&cg, &record)?;
        }
        w.finish_data_block(&cg)?;
        w.finalize()?;

        let mut bytes = std::fs::read(&path)?;
        let u64_at = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let link = u64_at(&bytes, 64 + 24) as usize + 24 + 16;
        let at = u64_at(&bytes, link) as usize;
        let header = BlockHeader::from_bytes(&bytes[at..])?;
        assert_eq!(header.id, "##DT");
        let records = bytes[at + 24..at + header.block_len as usize].to_vec();
        let (mut links, mut offsets) = (Vec::new(), Vec::new());
        for (i, part) in records.chunks(chunk).enumerate() {
            bytes.resize(bytes.len().next_multiple_of(8), 0);
            links.push(bytes.len() as u64);
            offsets.push((i * chunk) as u64);
            bytes.extend(encode(*b"DT", part, None));
        }
        assert!(links.len() > 20);
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        let list = bytes.len() as u64;
        bytes.extend(DataListBlock::new_variable(links, offsets).to_bytes()?);
        bytes[link..link + 8].copy_from_slice(&list.to_le_bytes());
        Ok(bytes)
    }

    #[test]
    fn read_many_inflates_each_block_once() -> Result<(), MdfError> {
        // Not a multiple of the record size, so records are split.
        let bytes = compressed(100_003)?;
        let blocks = MdfIndex::from_bytes(bytes.clone())?.channel_groups[0].data_blocks.len();
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(&bytes)?;
        let path = file.path().to_str().unwrap();
        let mdf = Mdf::from_bytes(bytes)?;
        let whole = ReadOptions::new();
        let window = ReadOptions::new().records(1_000, RECORDS - 2_000);
        for options in [&whole, &window] {
            let mapped = &mdf.raw.mmap[..];
            counted::take(mapped);
            let signals = mdf.read_many(&NAMES, options)?;
            assert_eq!(counted::take(mapped), vec![1; blocks]);
            for (name, signal) in NAMES.iter().zip(&signals) {
                let expected = mdf.read(name, options)?;
                assert_eq!(signal.values, expected.values, "{name}");
                assert_eq!(signal.timestamps, expected.timestamps, "{name}");
            }
            let index = MdfIndex::from_file(path)?;
            let mapped = index.mapping.open(path.as_ref())?;
            counted::take(&mapped);
            let from_index = index.read_many(&NAMES, options)?;
            assert_eq!(format!("{from_index:?}"), format!("{signals:?}"));
            assert_eq!(counted::take(&mapped), vec![1; blocks]);
        }
        Ok(())
    }
}
