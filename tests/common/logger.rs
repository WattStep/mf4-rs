//! Files as a data logger writes them: the records of all channel groups in
//! one data group, in the order they came in.

use super::{cn_data, raw_block};
use mf4_rs::DecodedValue;
use mf4_rs::blocks::dz_block::encode;

pub struct Logger {
    pub id_len: u8,
    /// Bytes of each data block, or 0 for one block with all data.
    pub block: usize,
    pub compressed: bool,
    pub frames: usize,
    /// Do not finalize: flags `0x25`, no counts, no sizes, no length of the
    /// last data block.
    pub open: bool,
}

impl Default for Logger {
    fn default() -> Self {
        Logger {
            id_len: 1,
            block: 0,
            compressed: false,
            frames: 100,
            open: false,
        }
    }
}

/// The channels that hold values, with their groups.
pub const CHANNELS: [(&str, &str); 7] = [
    ("CAN", "Time"),
    ("CAN", "ID"),
    ("CAN", "Data"),
    ("CAN", "Note"),
    ("CAN", "Checked"),
    ("LIN", "Time"),
    ("LIN", "Value"),
];

fn data(i: usize) -> Vec<u8> {
    (0..i % 9).map(|k| (i + k) as u8).collect()
}

fn note(i: usize) -> String {
    "n".repeat(i * 7 % 40) + &i.to_string()
}

/// Every third frame is followed by a LIN frame.
fn lin(i: usize) -> bool {
    i.is_multiple_of(3)
}

pub fn time(i: usize) -> f64 {
    i as f64 * 0.01
}

/// The values of `channel` after `frames` CAN frames.
pub fn expected(group: &str, channel: &str, frames: usize) -> Vec<Option<DecodedValue>> {
    let frames = (0..frames).filter(|&i| group == "CAN" || lin(i));
    let value = |i: usize| {
        Some(match channel {
            "Time" => DecodedValue::Float(time(i)),
            "ID" => DecodedValue::UnsignedInteger(1000 + i as u64),
            "Data" => DecodedValue::ByteArray(data(i)),
            "Note" => DecodedValue::String(note(i)),
            "Checked" if i.is_multiple_of(5) => return None,
            _ => DecodedValue::UnsignedInteger(i as u64 % 60_000),
        })
    };
    frames.map(value).collect()
}

impl Logger {
    pub fn build(&self) -> Vec<u8> {
        self.build_from(&self.records().concat())
    }

    /// The records, each with its id. A frame is its note, the frame, its
    /// data and maybe a LIN frame.
    pub fn records(&self) -> Vec<Vec<u8>> {
        let id = |group: u64| self.id(group).to_le_bytes()[..self.id_len as usize].to_vec();
        let text = |group: u64, text: &[u8], position: &mut u64| {
            let at = *position;
            *position += 4 + text.len() as u64;
            (at, [&id(group), &(text.len() as u32).to_le_bytes()[..], text].concat())
        };
        let mut records = Vec::new();
        let (mut data_end, mut note_end) = (0, 0);
        for i in 0..self.frames {
            let (note_at, note) = text(4, note(i).as_bytes(), &mut note_end);
            let (data_at, data) = text(2, &data(i), &mut data_end);
            let mut frame = id(1);
            frame.extend_from_slice(&time(i).to_le_bytes());
            frame.extend_from_slice(&(1000 + i as u32).to_le_bytes());
            frame.extend_from_slice(&data_at.to_le_bytes());
            frame.extend_from_slice(&note_at.to_le_bytes());
            frame.extend_from_slice(&((i % 60_000) as u16).to_le_bytes());
            frame.push(u8::from(i.is_multiple_of(5)));
            records.extend([note, frame, data]);
            if lin(i) {
                let mut frame = id(3);
                frame.extend_from_slice(&time(i).to_le_bytes());
                frame.extend_from_slice(&((i % 60_000) as u16).to_le_bytes());
                records.push(frame);
            }
        }
        records
    }

    fn id(&self, group: u64) -> u64 {
        match self.id_len {
            1 => group,
            n => group + (group << (8 * (n - 1))),
        }
    }

    /// A file with these data bytes.
    pub fn build_from(&self, records: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; 168];
        f[..8].copy_from_slice(if self.open { b"UnFinMF " } else { b"MDF     " });
        f[8..16].copy_from_slice(b"4.11    ");
        f[16..22].copy_from_slice(b"logger");
        f[28..30].copy_from_slice(&411u16.to_le_bytes());
        if self.open {
            f[60] = 0x25;
        }
        let push = |f: &mut Vec<u8>, block: Vec<u8>| {
            f.resize(f.len().next_multiple_of(8), 0);
            f.extend_from_slice(&block);
            (f.len() - block.len()) as u64
        };
        let name = |f: &mut Vec<u8>, name: &str| push(f, raw_block(b"##TX", &[], format!("{name}\0").as_bytes()));
        let count = |n: usize| if self.open { 0 } else { n as u64 };
        let lins = (0..self.frames).filter(|&i| lin(i)).count();
        let sizes = |f: fn(usize) -> usize| (0..self.frames).map(f).sum::<usize>();
        let group = |f: &mut Vec<u8>, next: u64, id: u64, n: usize, size: (u32, u32), title: &str, first: u64| {
            let mut data = vec![0u8; 32];
            data[..8].copy_from_slice(&self.id(id).to_le_bytes());
            data[8..16].copy_from_slice(&count(n).to_le_bytes());
            data[16] = u8::from(title.is_empty());
            data[24..28].copy_from_slice(&size.0.to_le_bytes());
            data[28..32].copy_from_slice(&size.1.to_le_bytes());
            let title = if title.is_empty() { 0 } else { name(f, title) };
            push(f, raw_block(b"##CG", &[next, first, title, 0, 0, 0], &data))
        };
        // Kind, sync, data type, byte offset, bits, flags; and the name.
        type Layout = (&'static str, u8, u8, u8, u32, u32, u32, u64);
        let channels = |f: &mut Vec<u8>, layout: &[Layout]| {
            layout
                .iter()
                .rev()
                .fold(0, |next, &(title, kind, sync, ty, at, bits, flags, texts)| {
                    let title = name(f, title);
                    let data = cn_data(kind, sync, ty, at, bits, flags, 0);
                    push(f, raw_block(b"##CN", &[next, 0, title, 0, 0, texts, 0, 0], &data))
                })
        };
        let time = ("Time", 2, 1, 4, 0, 64, 0, 0);
        let empty = channels(&mut f, &[time]);
        let empty = group(&mut f, 0, 5, 0, (8, 0), "Empty", empty);
        let size = |n: usize| if self.open { 0 } else { n as u32 };
        let notes = size(sizes(|i| note(i).len()));
        let notes = group(&mut f, empty, 4, self.frames, (notes, 0), "", 0);
        let value = ("Value", 0, 0, 0, 8, 16, 0, 0);
        let first = channels(&mut f, &[time, value]);
        let lin = group(&mut f, notes, 3, lins, (10, 0), "LIN", first);
        let texts = size(sizes(|i| data(i).len()));
        let texts = group(&mut f, lin, 2, self.frames, (texts, 0), "", 0);
        let layout = [
            time,
            ("ID", 0, 0, 0, 8, 32, 0, 0),
            ("Data", 1, 0, 10, 12, 64, 0, texts),
            ("Note", 1, 0, 7, 20, 64, 0, notes),
            ("Checked", 0, 0, 0, 28, 16, 2, 0),
        ];
        let first = channels(&mut f, &layout);
        let can = group(&mut f, texts, 1, self.frames, (30, 1), "CAN", first);
        // The data comes last.
        let mut dg = vec![0u8; 8];
        dg[0] = self.id_len;
        let dg = push(&mut f, raw_block(b"##DG", &[0, can, 0, 0], &dg));
        let hd = raw_block(b"##HD", &[dg, 0, 0, 0, 0, 0], &[0; 32]);
        f[64..168].copy_from_slice(&hd);
        let parts: Vec<&[u8]> = match self.block {
            0 => vec![records],
            n => records.chunks(n).collect(),
        };
        let mut list = 0;
        if self.block > 0 {
            // Flags: no equal length; the offset of each block.
            let mut data = vec![0u8; 8 + parts.len() * 8];
            data[4..8].copy_from_slice(&(parts.len() as u32).to_le_bytes());
            for i in 0..parts.len() {
                data[8 + i * 8..16 + i * 8].copy_from_slice(&((i * self.block) as u64).to_le_bytes());
            }
            list = push(&mut f, raw_block(b"##DL", &vec![0; 1 + parts.len()], &data));
            f[dg as usize + 40..dg as usize + 48].copy_from_slice(&list.to_le_bytes());
        }
        for (i, part) in parts.iter().enumerate() {
            let block = match self.compressed {
                true => encode(*b"DT", part, None),
                false => raw_block(b"##DT", &[], part),
            };
            if self.block > 1000 {
                // Something else between the blocks, which must stay there.
                push(&mut f, raw_block(b"##TX", &[], b"between\0"));
            }
            let at = push(&mut f, block);
            if self.open && !self.compressed && i + 1 == parts.len() {
                f[at as usize + 8..at as usize + 16].copy_from_slice(&24u64.to_le_bytes());
            }
            let link = match self.block {
                0 => dg as usize + 40,
                _ => list as usize + 32 + i * 8,
            };
            f[link..link + 8].copy_from_slice(&at.to_le_bytes());
            if self.open && !self.compressed {
                f.truncate(at as usize + 24 + part.len());
            }
        }
        f
    }
}
