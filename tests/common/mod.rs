//! Helpers shared by the test files: temporary paths, hand-built blocks, and
//! checks of files that are still being written.
#![allow(dead_code)] // Every test file uses some of them.

pub mod logger;

use mf4_rs::blocks::common::{BlockParse, DataType};
use mf4_rs::blocks::dz_block::DzBlock;
use mf4_rs::error::MdfError;
use mf4_rs::{ByteRangeReader, DecodedValue, Mdf, MdfIndex, MdfWriter, ReadOptions};
use std::borrow::Cow;
use std::cell::RefCell;
use std::io::{Cursor, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::rc::Rc;

/// A path in this test process's own temporary directory, with no file there.
pub fn tmp_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mf4rs_tests_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let _ = std::fs::remove_file(&path);
    path
}

/// [`tmp_path`] as a string.
pub fn tmp(name: &str) -> String {
    tmp_path(name).to_str().unwrap().to_string()
}

pub fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

pub fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

pub fn pad8(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(8), 0);
}

/// A whole block: header, links and data, padded to 8 bytes.
pub fn raw_block(id: &[u8; 4], links: &[u64], data: &[u8]) -> Vec<u8> {
    let len = 24 + links.len() * 8 + data.len();
    let mut b = Vec::new();
    b.extend_from_slice(id);
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&(len as u64).to_le_bytes());
    b.extend_from_slice(&(links.len() as u64).to_le_bytes());
    for l in links {
        b.extend_from_slice(&l.to_le_bytes());
    }
    b.extend_from_slice(data);
    while b.len() % 8 != 0 {
        b.push(0);
    }
    b
}

/// The data section of a `##CN` block.
pub fn cn_data(
    channel_type: u8,
    sync: u8,
    data_type: u8,
    byte_offset: u32,
    bits: u32,
    flags: u32,
    inval_bit: u32,
) -> Vec<u8> {
    let mut d = vec![channel_type, sync, data_type, 0];
    d.extend_from_slice(&byte_offset.to_le_bytes());
    d.extend_from_slice(&bits.to_le_bytes());
    d.extend_from_slice(&flags.to_le_bytes());
    d.extend_from_slice(&inval_bit.to_le_bytes());
    d.extend_from_slice(&[0; 4]); // precision, reserved, attachment count
    d.extend_from_slice(&[0; 48]); // ranges / limits
    d
}

/// The size of a full data block.
pub const BLOCK: usize = 4 * 1024 * 1024;

pub fn float(v: f64) -> DecodedValue {
    DecodedValue::Float(v)
}

/// Whether the file is marked as unfinalized.
pub fn is_marked(file: &[u8]) -> bool {
    match (&file[..8], &file[60..64]) {
        (b"UnFinMF ", [1, 0, 0, 0]) => true,
        (b"MDF     ", [0, 0, 0, 0]) => false,
        other => panic!("unexpected identification: {other:?}"),
    }
}

/// The addresses of the blocks of the data that the link field at `link` leads
/// to, and the length of the data in each: `id` blocks, or `##DZ` blocks that
/// replace them. Checks that every block on the way is whole, and that the
/// lists give the right offsets.
pub fn data_blocks(file: &[u8], link: usize, id: &[u8; 4]) -> Vec<(usize, usize)> {
    let whole = |at: usize| {
        assert!(
            at.is_multiple_of(8) && at + 24 <= file.len(),
            "link to {at} of {}",
            file.len()
        );
        let end = at + u64_at(file, at + 8) as usize;
        assert!(end <= file.len(), "the block at {at} ends at {end} of {}", file.len());
        &file[at..at + 4]
    };
    let block = |at: usize, zip_type: Option<u8>| {
        if whole(at) == b"##DZ" {
            assert_eq!(&file[at + 24..at + 26], &id[2..]);
            assert!(zip_type.is_none_or(|zip_type| zip_type == file[at + 26]));
            return (at, u64_at(file, at + 32) as usize);
        }
        assert!(zip_type.is_none());
        assert_eq!(&file[at..at + 4], id, "block at {at}");
        (at, u64_at(file, at + 8) as usize - 24)
    };
    let data = u64_at(file, link) as usize;
    if data == 0 {
        return Vec::new();
    }
    let (mut list, head) = match whole(data) {
        b"##DL" => (data, None),
        b"##HL" => (u64_at(file, data + 24) as usize, Some(data)),
        _ => return vec![block(data, None)],
    };
    let (mut blocks, mut offset) = (Vec::new(), 0);
    while list != 0 {
        assert_eq!(whole(list), b"##DL");
        let count = u64_at(file, list + 16) as usize - 1;
        let details = list + 32 + 8 * count;
        if let Some(head) = head {
            assert_eq!([file[head + 32], file[head + 33]], [file[details], 0]);
        }
        for i in 0..count {
            let block = block(
                u64_at(file, list + 32 + 8 * i) as usize,
                head.map(|head| file[head + 34]),
            );
            assert_eq!(head.is_some(), &file[block.0..block.0 + 4] == b"##DZ");
            let expected = if file[details] == 1 {
                u64_at(file, details + 8) * i as u64
            } else {
                u64_at(file, details + 8 + 8 * i)
            };
            assert_eq!(expected, offset);
            offset += block.1 as u64;
            blocks.push(block);
        }
        list = u64_at(file, list + 24) as usize;
    }
    blocks
}

/// Data group addresses, record counts and whole records in the file.
pub fn groups(file: &[u8]) -> Vec<(usize, u64, u64)> {
    let mut groups = Vec::new();
    let mut dg = u64_at(file, 64 + 24) as usize;
    while dg != 0 {
        let cg = u64_at(file, dg + 32) as usize;
        let size = u64::from(u32::from_le_bytes(file[cg + 96..cg + 100].try_into().unwrap()));
        let bytes: u64 = (data_blocks(file, dg + 40, b"##DT").iter())
            .map(|&(_, length)| length as u64)
            .sum();
        check_text(file, dg, cg, size as usize);
        groups.push((dg, u64_at(file, cg + 80), bytes.checked_div(size).unwrap_or(0)));
        dg = u64_at(file, dg + 24) as usize;
    }
    groups
}

/// The data in the blocks of [`data_blocks`], uncompressed.
pub fn contents<'a>(file: &'a [u8], link: usize, id: &[u8; 4]) -> Vec<Cow<'a, [u8]>> {
    (data_blocks(file, link, id).iter())
        .map(|&(at, length)| {
            let block = &file[at..at + u64_at(file, at + 8) as usize];
            let data = match DzBlock::from_bytes(block) {
                Ok(block) => block.decompress().unwrap().into(),
                Err(_) => Cow::from(&block[24..]),
            };
            assert_eq!(data.len(), length);
            data
        })
        .collect()
}

/// Check that every record leads to a whole value of each variable-length
/// channel, and return the sizes of the `##SD` blocks per channel.
pub fn check_text(file: &[u8], dg: usize, cg: usize, size: usize) -> Vec<Vec<usize>> {
    let mut sizes = Vec::new();
    let mut records = None;
    let mut cn = u64_at(file, cg + 32) as usize;
    while cn != 0 {
        if file[cn + 88] == 1 {
            let blocks = contents(file, cn + 64, b"##SD");
            // Where a value starts in the stream.
            let (mut starts, mut stream) = (std::collections::HashSet::new(), 0);
            for block in &blocks {
                let mut at = 0;
                while at < block.len() {
                    starts.insert((stream + at) as u64);
                    at += 4 + u32::from_le_bytes(block[at..at + 4].try_into().unwrap()) as usize;
                }
                assert_eq!(at, block.len(), "a value is cut");
                stream += at;
            }
            sizes.push(blocks.iter().map(|block| block.len()).collect());
            let offset = u32::from_le_bytes(file[cn + 92..cn + 96].try_into().unwrap()) as usize;
            for records in records.get_or_insert_with(|| contents(file, dg + 40, b"##DT")) {
                for record in records.chunks(size) {
                    let at = u64_at(record, offset);
                    assert!(starts.contains(&at), "no value at {at} of {stream}");
                }
            }
        }
        cn = u64_at(file, cn + 24) as usize;
    }
    sizes
}

/// The file as a reader sees it that ignores the unfinalized mark. The links
/// are checked too.
pub fn as_finished(mut file: Vec<u8>) -> Vec<u8> {
    groups(&file);
    file[..8].copy_from_slice(b"MDF     ");
    file[60..64].fill(0);
    file
}

/// The values of channel `v` of each group, equal in both readers. The count
/// in the file may only be behind when `behind` says so.
pub fn read_groups(file: Vec<u8>, behind: bool) -> Vec<Vec<f64>> {
    let mdf = Mdf::from_bytes(file.clone()).unwrap();
    let index = MdfIndex::from_bytes(file.clone()).unwrap();
    let mut index = index.open(Bytes(file));
    let groups = mdf.groups().unwrap();
    (groups.iter().enumerate())
        .map(|(position, group)| {
            let options = ReadOptions::new().group(position);
            let direct = mdf.values("v", &options).unwrap();
            assert_eq!(index.values("v", &options).unwrap(), direct);
            let count = direct.len() as u64;
            assert!(group.record_count == count || behind && group.record_count < count);
            direct
        })
        .collect()
}

/// What a reader finds in the file being written at `path`.
pub fn live(path: &str) -> Vec<Vec<f64>> {
    let file = std::fs::read(path).unwrap();
    assert!(is_marked(&file));
    let listed = read_groups(as_finished(file), false);
    // Opening the file finds these, and maybe more that is not listed yet.
    let opened = opened(path);
    assert_eq!(opened.len(), listed.len());
    for (opened, listed) in opened.iter().zip(&listed) {
        assert_eq!(&opened[..listed.len()], listed);
    }
    listed
}

/// The values of channel `v` of each group of the unfinished file at `path`.
fn opened(path: &str) -> Vec<Vec<f64>> {
    let mdf = Mdf::from_file(path).unwrap();
    let index = MdfIndex::from_file(path).unwrap();
    assert!(!mdf.finalized() && !index.finalized());
    (0..mdf.groups().unwrap().len())
        .map(|position| {
            let options = ReadOptions::new().group(position);
            let values = mdf.values("v", &options).unwrap();
            assert_eq!(index.values("v", &options).unwrap(), values);
            values
        })
        .collect()
}

/// Whether the file starts like one that was not finalized.
pub fn is_unfinished(bytes: &[u8]) -> bool {
    bytes.starts_with(b"UnFinMF ")
}

/// Whether two reads gave the same samples, or both an error.
fn same(read: Result<Vec<mf4_rs::Signal>, MdfError>, expected: &Result<Vec<mf4_rs::Signal>, MdfError>) -> bool {
    match (read, expected) {
        (Ok(read), Ok(expected)) => read.iter().zip(expected).all(|(a, b)| {
            let bits = |times: &[f64]| times.iter().map(|t| t.to_bits()).collect::<Vec<_>>();
            bits(&a.timestamps) == bits(&b.timestamps)
                && (a.values == b.values || format!("{:?}", a.values) == format!("{:?}", b.values))
        }),
        (read, expected) => read.is_err() && expected.is_err(),
    }
}

/// Check that opening `input` gives what is in `output`, which `repair_file`
/// made of it, or errors in the same places.
pub fn assert_opens_like(input: &str, output: &str) {
    let bytes = std::fs::read(input).unwrap();
    let opened = [Mdf::from_file(input), Mdf::from_bytes(bytes.clone())];
    let repaired = match Mdf::from_file(output) {
        Ok(repaired) => repaired,
        Err(_) => return assert!(opened.iter().all(Result::is_err), "{input} can be opened"),
    };
    assert!(repaired.finalized());
    let opened = opened.map(|mdf| mdf.unwrap());
    let groups = match repaired.groups() {
        Ok(groups) => groups,
        Err(_) => return assert!(opened.iter().all(|mdf| mdf.groups().is_err()), "groups of {input}"),
    };
    let marked = is_unfinished(&bytes);
    for mdf in &opened {
        assert_eq!(mdf.finalized(), !marked);
        assert_eq!(mdf.groups().unwrap(), groups);
    }
    let indexes = match (MdfIndex::from_file(input), MdfIndex::from_file(output)) {
        (Ok(index), Ok(expected)) => {
            assert_eq!(index.finalized(), !marked);
            assert_eq!(index.groups().unwrap(), groups);
            let loaded = MdfIndex::from_json(&index.to_json().unwrap()).unwrap();
            assert_eq!(loaded.finalized(), !marked);
            assert_eq!(loaded.groups().unwrap(), groups);
            let mut both = [index, loaded];
            both.iter_mut().for_each(|index| index.set_source(input));
            Some((both, expected))
        }
        (index, expected) => {
            assert!(index.is_err() && expected.is_err(), "index of {input}");
            None
        }
    };
    let compare = |names: &[&str], options: &ReadOptions| {
        let expected = repaired.read_many(names, options);
        for mdf in &opened {
            assert!(same(mdf.read_many(names, options), &expected), "{names:?} of {input}");
        }
        // For damaged data, an index can differ from `Mdf`.
        let (indexes, by_index) = match &indexes {
            Some((indexes, index)) => (&indexes[..], index.read_many(names, options)),
            None => return expected,
        };
        for index in indexes {
            assert!(
                same(index.read_many(names, options), &by_index),
                "{names:?} of an index of {input}"
            );
        }
        if let (Ok(expected), Ok(_)) = (&expected, &by_index) {
            assert!(
                same(by_index, &Ok(expected.clone())),
                "{names:?} of the index of {output}"
            );
        }
        expected
    };
    for (position, group) in groups.iter().enumerate() {
        let options = ReadOptions::new().group(position);
        let names: Vec<_> = group.channels.iter().filter_map(|c| c.name.as_deref()).collect();
        for name in &names {
            if let Ok(all) = compare(&[name], &options) {
                let records = all[0].values.len() as u64;
                let _ = compare(&[name], &options.clone().records(records / 3, records / 2));
            }
        }
        let _ = compare(&names, &options);
    }
}

/// What a reader finds in the finished file at `path`.
pub fn finished(path: &str) -> Vec<Vec<f64>> {
    let file = std::fs::read(path).unwrap();
    assert!(!is_marked(&file));
    read_groups(file, false)
}

pub struct Bytes(pub Vec<u8>);

impl ByteRangeReader for Bytes {
    type Error = MdfError;

    fn read_range(&mut self, offset: u64, length: u64) -> Result<Vec<u8>, MdfError> {
        Ok(self.0[offset as usize..(offset + length) as usize].to_vec())
    }
}

pub fn count_up(count: usize) -> Vec<f64> {
    (0..count).map(|i| i as f64).collect()
}

/// Start `count` groups whose records are a float `v` and `padding` bytes.
pub fn start(w: &mut MdfWriter, count: usize, padding: u32) -> Vec<String> {
    w.init_mdf_file().unwrap();
    let mut ids = Vec::new();
    for _ in 0..count {
        let g = w.add_channel_group(None).unwrap();
        let v = w.add_float_channel(&g, "v").unwrap();
        if padding > 0 {
            w.add_channel_with(&g, Some(&v), |c| {
                c.name = Some("padding".into());
                c.data_type = DataType::ByteArray;
                c.bit_count = padding * 8;
            })
            .unwrap();
        }
        ids.push(g);
    }
    for g in &ids {
        w.start_data_block(g).unwrap();
    }
    ids
}

pub fn record(i: usize, padding: u32) -> Vec<DecodedValue> {
    let mut record = vec![float(i as f64)];
    if padding > 0 {
        record.push(DecodedValue::ByteArray(vec![i as u8; padding as usize]));
    }
    record
}

pub fn write(w: &mut MdfWriter, group: &str, range: std::ops::Range<usize>, padding: u32) {
    for i in range {
        w.write_record(group, &record(i, padding)).unwrap();
    }
}

/// A file in memory that others can look at, whose writes start to fail.
#[derive(Clone, Default)]
pub struct Shared(pub Rc<RefCell<State>>);

#[derive(Default)]
pub struct State {
    pub file: Cursor<Vec<u8>>,
    /// Operations so far, and the ones that fail.
    pub done: usize,
    pub failing: std::ops::Range<usize>,
    /// Check the file after every change of a link, length or count, and after
    /// every failure, once it has two groups.
    pub check: bool,
    /// The end of what was written without an error, and the last block that
    /// was appended.
    pub end: usize,
    pub last_block: usize,
    /// Gets the same bytes, for tests that read a file by its path.
    copy: Option<std::fs::File>,
}

/// Go through the file by the lengths in the block headers. Only the last block
/// may be too short or cut off.
fn walk(file: &[u8], last_block: usize) {
    let (mut at, mut previous) = (64, 0);
    while at + 24 <= file.len() {
        let header = &file[at..at + 24];
        let length = u64_at(header, 8);
        let valid = header.starts_with(b"##") && header[2..4].iter().all(u8::is_ascii_uppercase) && length >= 24;
        if !valid {
            assert_eq!(previous, last_block, "no block at {at}");
            return;
        }
        previous = at;
        at = (at + length as usize).next_multiple_of(8);
    }
    assert_eq!(previous, last_block, "the block at {previous} hides the last one");
}

/// How a scenario makes its writer: from a path and the size of the buffer.
pub type Open = fn(&str, usize) -> MdfWriter;

pub fn on_disk(path: &str, capacity: usize) -> MdfWriter {
    MdfWriter::new_with_capacity(path, capacity).unwrap()
}

/// A writer that also has its blocks checked after every operation.
pub fn walked(path: &str, _: usize) -> MdfWriter {
    let shared = Shared::default();
    shared.0.borrow_mut().copy = Some(std::fs::File::create(path).unwrap());
    MdfWriter::new_from_writer(shared)
}

impl Shared {
    pub fn failing(failing: std::ops::Range<usize>) -> Self {
        let shared = Shared::default();
        shared.0.borrow_mut().failing = failing;
        shared
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.0.borrow().file.get_ref().clone()
    }
}

impl State {
    /// `size` is how many bytes are written.
    fn run<T>(
        &mut self,
        size: usize,
        work: impl FnOnce(&mut Cursor<Vec<u8>>, bool) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        self.done += 1;
        let fails = self.failing.contains(&(self.done - 1));
        let result = work(&mut self.file, fails);
        if self.check && (fails || size == 8) {
            for (_, count, records) in groups(self.file.get_ref()) {
                assert!(count <= records);
            }
        }
        result
    }
}

impl Write for Shared {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let mut state = self.0.borrow_mut();
        let start = state.file.position() as usize;
        let written = state.run(data.len(), |file, fails| {
            if !fails {
                return file.write(data);
            }
            // As a full disk: some of the bytes, but no broken 8-byte patch.
            if data.len() > 64 {
                file.write_all(&data[..data.len() / 2])?;
            }
            Err(std::io::Error::other("the test disk is full"))
        });
        if written.is_ok() {
            if start >= state.end && data.len() >= 24 && data.starts_with(b"##") {
                state.last_block = start;
            }
            state.end = state.end.max(start + data.len());
            if let Some(copy) = &mut state.copy {
                copy.seek(SeekFrom::Start(start as u64))?;
                copy.write_all(data)?;
            }
        }
        if state.end > 64 {
            walk(&state.file.get_ref()[..state.end], state.last_block);
        }
        written
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.borrow_mut().run(0, |_, fails| match fails {
            true => Err(std::io::Error::other("the test disk is full")),
            false => Ok(()),
        })
    }
}

impl Seek for Shared {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.0.borrow_mut().file.seek(to)
    }
}

/// A group with a float `v`, a text `s` and bytes `b`.
pub fn text_group(w: &mut MdfWriter) -> String {
    let g = w.add_channel_group(None).unwrap();
    w.add_float_channel(&g, "v").unwrap();
    w.add_string_channel(&g, "s").unwrap();
    w.add_channel(&g, "b", DataType::ByteArray).unwrap();
    g
}

/// Texts of very different lengths, some of them empty.
pub fn text(i: usize) -> String {
    let length = [0, 1, 3, 40, 1000][i % 5];
    format!("{i:0length$}").chars().take(length).collect()
}

pub fn text_record(i: usize) -> [DecodedValue; 3] {
    [
        float(i as f64),
        DecodedValue::String(text(i)),
        DecodedValue::ByteArray(text(i * 7 + 1).into_bytes()),
    ]
}

/// Both readers find exactly the first `counts` records of [`text_record`].
pub fn check_text_records(file: Vec<u8>, counts: &[usize]) {
    let mdf = Mdf::from_bytes(file.clone()).unwrap();
    let index = MdfIndex::from_bytes(file.clone()).unwrap();
    let mut index = index.open(Bytes(file));
    for (group, &count) in counts.iter().enumerate() {
        assert_eq!(mdf.groups().unwrap()[group].record_count, count as u64);
        let options = ReadOptions::new().group(group);
        for (position, channel) in ["v", "s", "b"].into_iter().enumerate() {
            let expected: Vec<_> = (0..count).map(|i| Some(text_record(i)[position].clone())).collect();
            assert!(mdf.read(channel, &options).unwrap().values == expected, "{channel}");
            assert!(index.read(channel, &options).unwrap().values == expected, "{channel}");
        }
    }
}

pub fn live_file(path: &str) -> Vec<u8> {
    let file = std::fs::read(path).unwrap();
    assert!(is_marked(&file));
    as_finished(file)
}
