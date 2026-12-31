//! Implementation of the MdfWriter struct split across several submodules

use std::collections::{HashMap, HashSet};

use crate::blocks::channel_block::ChannelBlock;
use crate::error::MdfError;
use crate::writer::mdf_writer::data::ChannelEncoder;
use crate::writer::mdf_writer::vlsd::SignalStream;

mod can;
mod compress;
/// Data blocks and records.
pub mod data;
mod init;
mod io;
mod publish;
pub(crate) mod simple;
mod vlsd;

/// Helper structure tracking an open DTBLOCK during writing
struct OpenDataBlock {
    /// Address of the group's `##CG` block.
    cg_position: u64,
    start_pos: u64,
    record_size: usize,
    record_count: u64,
    /// Total number of records written across all DT blocks for this group
    total_record_count: u64,
    channels: Vec<ChannelBlock>,
    /// The group's `##DT` blocks, the current one last. When compressing: the
    /// `##DZ` blocks given to the compression so far.
    data: BlockChain,
    /// The group's record count in the file.
    published_records: u64,
    /// The record being encoded. Every record sets all channels, and the bytes
    /// between them stay zero, so it is never cleared. Empty for raw records.
    record_buf: Vec<u8>,
    /// When compressing: the last `record_count` records, which are not in any
    /// block yet. `None` if records go straight to the file.
    buffer: Option<Vec<u8>>,
    /// Precomputed per-channel encoders
    encoders: Vec<ChannelEncoder>,
    /// Whether records refer to variable-length values. A reader may then only
    /// reach a `##DT` block that takes no more records: its length cannot be
    /// kept right without showing records whose values are not in the file yet.
    has_text: bool,
    /// The values of each variable-length channel (channel_type == 1), `None`
    /// for the other channels. Empty for raw records.
    signals: Vec<Option<SignalStream>>,
}

/// The blocks that hold one stream of bytes (a group's records, or a channel's
/// variable-length values) and how far the file already lists and links them.
struct BlockChain {
    /// The link field that leads to the stream: `dg_data` or `cn_data`.
    link: u64,
    /// `hl_zip_type` if the blocks are compressed.
    zip_type: Option<u8>,
    positions: Vec<u64>,
    /// Where the (uncompressed) data of each block starts in the stream. More
    /// than `positions` while blocks are being compressed.
    offsets: Vec<u64>,
    /// The first blocks that a written `##DL` names. A block that is alone
    /// needs none: the link field leads there.
    listed: usize,
    /// The last `##DL` of the chain, once there is one.
    last_list: Option<u64>,
    /// A link field and the address to put there: what it leads to is written,
    /// but not reachable yet.
    unlinked: Option<(u64, u64)>,
    /// The first blocks a reader of the file can reach. The length of the last
    /// of them may only cover bytes that are in the file.
    reachable: usize,
}

/// The last block in the file, if the length in its header may be out of date.
#[derive(Clone, Copy)]
struct Tail {
    position: u64,
    /// The length in its header.
    length: u64,
    /// Set for a `##DT` block that a reader can reach.
    reachable: Option<ReachableRecords>,
}

/// What it takes to keep a group's record count right with the length of its
/// last `##DT` block.
#[derive(Clone, Copy)]
struct ReachableRecords {
    cg_position: u64,
    /// Records in the blocks before.
    before: u64,
    record_size: u64,
}

/// Writer for MDF blocks, ensuring 8-byte alignment and zero padding.
/// Tracks block positions and supports updating links at a later stage.
pub struct MdfWriter {
    file: Box<dyn io::Backend>,
    offset: u64,
    /// Every other block has the right length: whoever goes through the file
    /// from block to block, as the repair does, never meets the inside of one.
    tail: Option<Tail>,
    /// Make records readable while writing. Off for the temporary files of cut
    /// and merge, which nobody reads before they are complete.
    live: bool,
    /// Whether the caller asked for `sync` at any time. From then on, what a
    /// link, a length or a count refers to is forced onto the physical disk
    /// before it: otherwise a power cut could leave the new link without the
    /// new block, and records that were safe could not be found.
    sync_used: bool,
    /// The file's length when it was last forced onto the disk; 0 without
    /// `sync`. Only blocks before it can be reached after a power cut.
    synced_to: u64,
    /// Links from those blocks to blocks behind them: `(position, address)`.
    /// They are set once what they lead to is on the disk, too.
    held_links: Vec<(u64, u64)>,
    /// The file's length when records were last published.
    published_at: u64,
    /// The bytes that the last publishing appended: `##SD` and `##DL` blocks.
    appended: std::ops::Range<u64>,
    #[cfg(not(target_arch = "wasm32"))]
    flush_timer: Option<publish::FlushTimer>,
    /// Set when compressing.
    compressor: Option<compress::Compressor>,
    /// Whether a data block or signal data was ever started.
    data_started: bool,
    block_positions: HashMap<String, u64>,
    /// How many ids [`MdfWriter::next_id`] has given out per prefix.
    id_counters: HashMap<&'static str, usize>,
    attachment_count: usize,
    open_dts: HashMap<String, OpenDataBlock>,
    /// Groups whose `finish_data_block` failed: `finalize` tries again.
    unfinished_dts: HashMap<String, OpenDataBlock>,
    /// Signal data that the caller writes, by channel id: open between
    /// `start_signal_data_block` and `finish_signal_data_block`.
    signal_streams: HashMap<String, SignalStream>,
    /// Bytes of variable-length values in all streams that are not written
    /// yet, but those of the record being written.
    pending_text: usize,
    last_dg: Option<String>,
    cg_to_dg: HashMap<String, String>,
    cg_offsets: HashMap<String, usize>,
    cg_channels: HashMap<String, Vec<ChannelBlock>>,
    /// Parallel to `cg_channels`: writer-side channel ids (cn_*) per channel
    /// group, in the same order. Used to look up VLSD channel ids when the
    /// open DT block emits its SD block.
    cg_channel_ids: HashMap<String, Vec<String>>,
    channel_map: HashMap<String, (String, usize)>,
    /// The groups of `add_can_group`, whose channels are fixed.
    can_groups: HashSet<String>,
    /// invalidation_bytes_nr configured for each channel group (captured from
    /// the `add_channel_group` closure). `start_data_block` includes these
    /// bytes (zero-filled) in the record layout so the declared record stride
    /// matches the written stride.
    cg_inval_bytes: HashMap<String, u32>,
    /// `cg_data_bytes` of the groups whose records are being written or are
    /// written: their data block cannot be started again, and no channel can
    /// be added behind these bytes.
    started_groups: HashMap<String, u32>,
}

impl std::fmt::Debug for MdfWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MdfWriter")
            .field("offset", &self.offset)
            .field("channel_groups", &self.cg_channels.len())
            .field("open_data_blocks", &self.open_dts.len())
            .finish_non_exhaustive()
    }
}
