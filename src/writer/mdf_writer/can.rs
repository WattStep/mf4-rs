//! Raw CAN frames in the layout of ASAM bus logging, which other tools need to
//! recognise a group as bus traffic.

use super::MdfWriter;
use crate::blocks::channel_block::{CN_FLAG_BUS_EVENT, ChannelBlock};
use crate::blocks::channel_group_block::{CG_FLAG_BUS_EVENT, CG_FLAG_PLAIN_BUS_EVENT};
use crate::blocks::common::DataType;
use crate::error::MdfError;
use crate::types::CanFrame;

/// The frame types there is a group layout for.
const FRAME_TYPES: [&str; 2] = ["CAN_DataFrame", "CAN_ErrorFrame"];

/// Data bytes of a classic CAN frame.
const MAX_DATA: usize = 8;

// Byte offsets in a record. The time comes first; the data comes last, so that
// longer frames would only make the record longer.
const ID: usize = 8;
const IDE: usize = 12;
const BUS_CHANNEL: usize = 13;
const DLC: usize = 14;
const DATA_LENGTH: usize = 15;
const DIR: usize = 16;
const DATA_BYTES: usize = 17;
const RECORD_SIZE: usize = DATA_BYTES + MAX_DATA;

/// The members of the frame structure: name, byte offset, width in bits.
const MEMBERS: [(&str, usize, u32); 7] = [
    ("BusChannel", BUS_CHANNEL, 8),
    ("ID", ID, 29),
    ("IDE", IDE, 1),
    ("DLC", DLC, 4),
    ("DataLength", DATA_LENGTH, 7),
    ("DataBytes", DATA_BYTES, 8 * MAX_DATA as u32),
    ("Dir", DIR, 1),
];

impl MdfWriter {
    /// Add a channel group for raw CAN frames and return its id. Then call
    /// [`start_data_block`](Self::start_data_block) and
    /// [`write_can_frame`](Self::write_can_frame).
    ///
    /// `frame_type` is `"CAN_DataFrame"`, or `"CAN_ErrorFrame"` for the error
    /// frames, which belong in a group of their own. It is also the group's
    /// name if `name` is `None`.
    ///
    /// The group has the layout of ASAM bus logging: the time channel
    /// `Timestamp` and a structure named after the frame type with the members
    /// `BusChannel`, `ID` (without the bit for extended ones), `IDE` (1 for an
    /// extended ID), `DLC`, `DataLength`, `DataBytes` (always 8 bytes, filled up
    /// with zeros) and `Dir` (1 for a transmitted frame). The full name of a
    /// member is, for example, `CAN_DataFrame.ID`. The group takes no other
    /// channels.
    pub fn add_can_group(&mut self, frame_type: &str, name: Option<&str>) -> Result<String, MdfError> {
        if !FRAME_TYPES.contains(&frame_type) {
            return Err(MdfError::InvalidArgument(format!(
                "unknown CAN frame type '{frame_type}': use {}",
                FRAME_TYPES.join(" or ")
            )));
        }
        let group = self.add_channel_group_with(None, |cg| {
            cg.flags = CG_FLAG_BUS_EVENT | CG_FLAG_PLAIN_BUS_EVENT;
            cg.path_separator = b'.'.into();
        })?;
        self.set_channel_group_name(&group, name.unwrap_or(frame_type))?;
        self.set_channel_group_source(&group, "BUS", "CAN", Some("CAN"), Some("CAN"))?;
        let time = self.add_time_channel(&group, "Timestamp")?;
        self.set_channel_unit(&time, "s")?;
        let frame = self.add_channel_with(&group, Some(&time), |ch| {
            *ch = member(
                frame_type.into(),
                DataType::ByteArray,
                ID,
                8 * (RECORD_SIZE - ID) as u32,
            );
        })?;
        // cn_composition of the structure, then cn_cn_next of each member.
        let mut link = (frame, 32);
        for (name, offset, bits) in MEMBERS {
            let data_type = match name {
                "DataBytes" => DataType::ByteArray,
                _ => DataType::UnsignedIntegerLE,
            };
            let id = self.write_channel(&member(format!("{frame_type}.{name}"), data_type, offset, bits))?;
            self.update_block_link(&link.0, link.1, &id)?;
            link = (id, 24);
        }
        self.can_groups.insert(group.clone());
        Ok(group)
    }

    /// Append one CAN frame to a group of [`add_can_group`](Self::add_can_group).
    ///
    /// Refused are more than 8 data bytes, and an ID of more than 11 bits, or
    /// 29 for an extended one. Write frames in the order of their time: readers
    /// search the time channel.
    pub fn write_can_frame(&mut self, group_id: &str, frame: &CanFrame<'_>) -> Result<(), MdfError> {
        if !self.can_groups.contains(group_id) {
            return Err(MdfError::InvalidArgument(format!(
                "'{group_id}' is not a group of add_can_group"
            )));
        }
        let bits = if frame.extended { 29 } else { 11 };
        if frame.id >> bits != 0 {
            return Err(MdfError::InvalidArgument(format!(
                "the CAN ID {:#x} does not fit {bits} bits",
                frame.id
            )));
        }
        let length = frame.data.len();
        if length > MAX_DATA {
            return Err(MdfError::InvalidArgument(format!(
                "a CAN frame has at most {MAX_DATA} data bytes, got {length}"
            )));
        }
        let mut record = [0; RECORD_SIZE];
        record[..ID].copy_from_slice(&frame.time.to_le_bytes());
        record[ID..IDE].copy_from_slice(&frame.id.to_le_bytes());
        record[IDE] = frame.extended.into();
        record[BUS_CHANNEL] = frame.bus_channel;
        // The same up to 8 bytes.
        record[DLC] = length as u8;
        record[DATA_LENGTH] = length as u8;
        record[DIR] = frame.transmitted.into();
        record[DATA_BYTES..DATA_BYTES + length].copy_from_slice(frame.data);
        self.write_raw_record(group_id, &record)
    }
}

fn member(name: String, data_type: DataType, offset: usize, bits: u32) -> ChannelBlock {
    ChannelBlock {
        name: Some(name),
        data_type,
        byte_offset: offset as u32,
        bit_count: bits,
        flags: CN_FLAG_BUS_EVENT,
        ..Default::default()
    }
}
