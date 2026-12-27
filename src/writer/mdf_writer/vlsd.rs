// Variable-length signal data (##SD / ##DL) writing for MdfWriter
//
// Values are collected in memory and written as ##SD blocks when about 4 MB
// are pending, or when their records are published. An ##SD block ends the ##DT
// block before it, so this happens where a new ##DT block starts anyway.
use super::data::text_is_due;
use super::*;
use crate::blocks::channel_block::CN_DATA_LINK;
use crate::blocks::common::BlockHeader;
use crate::blocks::data_list_block::DataListBlock;
use crate::blocks::dz_block::ZIP_TYPE_DEFLATE;

/// Maximum payload size of a single ##SD fragment before we split into a new
/// fragment and chain via ##DL. Mirrors the DT splitting threshold used in
/// `data.rs`.
const MAX_SD_BLOCK_SIZE: u64 = 4 * 1024 * 1024;

/// The length prefix of a signal data entry.
pub(super) fn entry_length(payload: &[u8]) -> Result<[u8; 4], MdfError> {
    u32::try_from(payload.len()).map(u32::to_le_bytes).map_err(|_| {
        MdfError::InvalidArgument(format!(
            "a variable-length value of {} bytes cannot be written: the limit is 4 GiB",
            payload.len()
        ))
    })
}

/// The variable-length values of one channel: a stream of
/// `[u32 length][payload]` entries, cut into `##SD` blocks between entries.
pub(super) struct SignalStream {
    /// Written blocks. `None` for a channel without a block in this file,
    /// whose values are dropped.
    chain: Option<BlockChain>,
    /// Whether blocks are written by the compression, not from `pending`.
    compressed: bool,
    /// Entries that are not in a block yet.
    pending: Vec<u8>,
    /// Bytes of `pending` that belong to written records.
    kept: usize,
    /// Where `pending` starts in the stream.
    start: u64,
}

impl SignalStream {
    /// For the channel block at `position`.
    pub(super) fn new(position: Option<u64>, compressed: bool) -> Self {
        let zip_type = compressed.then_some(ZIP_TYPE_DEFLATE);
        SignalStream {
            chain: position.map(|position| BlockChain::new(position + CN_DATA_LINK, zip_type)),
            compressed,
            pending: Vec::new(),
            kept: 0,
            start: 0,
        }
    }

    /// The offset of the next entry in the stream: what its record holds.
    pub(super) fn end(&self) -> u64 {
        self.start + self.pending.len() as u64
    }

    pub(super) fn append(&mut self, length: [u8; 4], payload: &[u8]) {
        self.pending.extend_from_slice(&length);
        self.pending.extend_from_slice(payload);
    }

    /// Keep the entries appended since the last call.
    pub(super) fn keep(&mut self) {
        self.kept = self.pending.len();
    }

    /// Drop the entries appended since the last [`keep`](Self::keep).
    pub(super) fn undo(&mut self) {
        self.pending.truncate(self.kept);
    }

    /// Bytes of the kept entries.
    pub(super) fn kept(&self) -> usize {
        self.kept
    }

    /// Where the kept entries start in the stream.
    pub(super) fn start(&self) -> u64 {
        self.start
    }

    /// Take the kept entries out of the stream.
    pub(super) fn take_kept(&mut self) -> Vec<u8> {
        let rest = self.pending.split_off(self.kept);
        self.start += self.kept as u64;
        self.kept = 0;
        std::mem::replace(&mut self.pending, rest)
    }

    /// Whether values of records that could be published are not in a listed
    /// block. When compressing, records are written after their values, so
    /// those that are still in memory belong to later records.
    pub(super) fn is_pending(&self) -> bool {
        (self.kept > 0 && !self.compressed) || self.chain.as_ref().is_some_and(|chain| !chain.is_listed())
    }

    pub(super) fn link(&self) -> Option<u64> {
        self.chain.as_ref().map(|chain| chain.link)
    }

    pub(super) fn chain(&mut self) -> Option<&mut BlockChain> {
        self.chain.as_mut()
    }
}

impl MdfWriter {
    /// Begin recording a ##SD chain for the given VLSD channel.
    ///
    /// For records written with [`write_raw_record`](Self::write_raw_record): each holds the offset of
    /// its entry among those of [`write_signal_data`](Self::write_signal_data), where an entry takes 4
    /// bytes more than its value. Write a value before the record that refers
    /// to it, so that whoever reads the file meanwhile finds it.
    pub fn start_signal_data_block(&mut self, cn_id: &str) -> Result<(), MdfError> {
        if self.signal_streams.contains_key(cn_id) {
            return Err(MdfError::InvalidArgument(
                "signal data block already open for this channel".into(),
            ));
        }
        let position = self
            .get_block_position(cn_id)
            .ok_or_else(|| MdfError::InvalidArgument(format!("Channel block '{cn_id}' not found")))?;
        let stream = SignalStream::new(Some(position), self.compressor.is_some());
        self.signal_streams.insert(cn_id.to_string(), stream);
        self.data_started = true;
        Ok(())
    }

    /// Append one VLSD entry for the channel. Entries are written out when about
    /// 4 MB are pending.
    pub fn write_signal_data(&mut self, cn_id: &str, payload: &[u8]) -> Result<(), MdfError> {
        let unknown = || MdfError::InvalidArgument("no open signal data block for this channel".into());
        if !self.signal_streams.contains_key(cn_id) {
            return Err(unknown());
        }
        let length = entry_length(payload)?;
        let size = length.len() + payload.len();
        if let Some(compressor) = &mut self.compressor {
            if text_is_due(self.pending_text, size) {
                self.submit_pending(None, false)?;
                self.collect(None)?;
            } else if compressor.is_due() {
                self.collect(None)?;
            }
        } else if text_is_due(self.pending_text, size) {
            // Not published: a record may be waiting for this entry.
            self.write_pending()?;
        }
        let stream = self.signal_streams.get_mut(cn_id).ok_or_else(unknown)?;
        stream.append(length, payload);
        stream.keep();
        self.pending_text += size;
        self.flush_if_due()
    }

    /// Write what is left of the VLSD entries and link all of them to the
    /// channel: as one ##SD block, or several in a ##DL list.
    pub fn finish_signal_data_block(&mut self, cn_id: &str) -> Result<(), MdfError> {
        let (key, mut stream) = self
            .signal_streams
            .remove_entry(cn_id)
            .ok_or_else(|| MdfError::InvalidArgument("no open signal data block for this channel".into()))?;
        let result = self.complete_signal(&mut stream).and_then(|link| {
            if self.live {
                self.file.flush()?;
            }
            link.map_or(Ok(()), |(link, address)| self.update_link(link, address))
        });
        if result.is_err() {
            // Still open, so that `finalize` does not call the file complete.
            self.signal_streams.insert(key, stream);
        }
        result
    }

    /// Write the kept entries of `stream` as one `##SD` block. When compressing
    /// that is done elsewhere.
    pub(super) fn write_signal_entries(&mut self, stream: &mut SignalStream) -> Result<(), MdfError> {
        if stream.kept == 0 || stream.compressed {
            return Ok(());
        }
        if let Some(chain) = &mut stream.chain {
            let sd_id = self.next_id("sd");
            let position = self.write_signal_block(&stream.pending[..stream.kept], &sd_id)?;
            chain.positions.push(position);
            chain.offsets.push(stream.start);
        }
        stream.start += stream.kept as u64;
        self.pending_text -= stream.kept;
        stream.pending.drain(..stream.kept);
        // Do not hold on to the memory of one large value.
        stream.pending.shrink_to(stream.kept.min(MAX_SD_BLOCK_SIZE as usize));
        stream.kept = 0;
        Ok(())
    }

    /// Write the rest of `stream` and the final list of its blocks. Returns the
    /// link field of the channel and the address to put there.
    pub(super) fn complete_signal(&mut self, stream: &mut SignalStream) -> Result<Option<(u64, u64)>, MdfError> {
        if stream.compressed {
            self.submit_stream(stream)?;
            self.write_compressed()?;
        }
        self.write_signal_entries(stream)?;
        let Some(chain) = &mut stream.chain else {
            return Ok(None);
        };
        self.claim_written(chain);
        let address = match chain.positions[..] {
            // Even a channel without values gets a block.
            [] => {
                let sd_id = self.next_id("sd");
                self.write_signal_block(&[], &sd_id)?
            }
            [only] => only,
            _ => {
                let list = DataListBlock::new_variable(chain.positions.clone(), chain.offsets.clone());
                let dl_id = self.next_id("dl");
                let list = self.write_block_with_id(&list.to_bytes()?, &dl_id)?;
                self.write_list_head(chain, list, false)?
            }
        };
        Ok(Some((chain.link, address)))
    }

    /// Write `buffer`, a sequence of `[u32 length][payload]` entries, as one
    /// ##SD block or several in a ##DL list. Returns the address for the
    /// channel's data link.
    pub(crate) fn write_signal_stream(&mut self, buffer: &[u8]) -> Result<u64, MdfError> {
        // Split the buffered VLSD stream into ##SD fragments at u32-length
        // entry boundaries so no entry straddles a fragment.
        let max_payload = (MAX_SD_BLOCK_SIZE - 24) as usize;
        let mut fragments: Vec<&[u8]> = Vec::new();
        let mut start = 0usize;
        let mut cursor = 0usize;
        while cursor < buffer.len() {
            // Read entry length prefix.
            if cursor + 4 > buffer.len() {
                return Err(MdfError::InvalidArgument(
                    "VLSD buffer truncated mid-length-prefix".into(),
                ));
            }
            let len = u32::from_le_bytes(buffer[cursor..cursor + 4].try_into().unwrap()) as usize;
            let entry_end = cursor + 4 + len;
            if entry_end > buffer.len() {
                return Err(MdfError::InvalidArgument("VLSD buffer truncated mid-payload".into()));
            }
            // If adding this entry would exceed the fragment cap, flush the
            // current fragment first (without the new entry).
            if entry_end - start > max_payload && cursor > start {
                fragments.push(&buffer[start..cursor]);
                start = cursor;
            }
            cursor = entry_end;
        }
        if start < buffer.len() {
            fragments.push(&buffer[start..]);
        }
        if fragments.is_empty() {
            // Even an empty VLSD chain still needs an ##SD block so the
            // channel.data link is valid. Emit a single zero-length ##SD.
            fragments.push(&[]);
        }

        // Emit the ##SD fragments in order.
        let mut sd_positions: Vec<u64> = Vec::with_capacity(fragments.len());
        let mut sd_sizes: Vec<u64> = Vec::with_capacity(fragments.len());
        for fragment in &fragments {
            let block_len = 24u64 + fragment.len() as u64;
            let sd_id = self.next_id("sd");
            let pos = self.write_signal_block(fragment, &sd_id)?;
            sd_positions.push(pos);
            sd_sizes.push(block_len);
        }

        if sd_positions.len() == 1 {
            Ok(sd_positions[0])
        } else {
            // SD fragments have variable sizes (split at entry boundaries to
            // keep entries from straddling fragments), so we cannot use the
            // equal-length form. Emit `flags = 0` with a per-fragment virtual
            // offset list — this is what spec-conformant random-access readers
            // (e.g. asammdf, Vector) use to resolve the inline VLSD offsets in
            // parent records back to a fragment + intra-fragment position.
            let mut virtual_offsets: Vec<u64> = Vec::with_capacity(sd_sizes.len());
            let mut acc: u64 = 0;
            for &block_len in &sd_sizes {
                virtual_offsets.push(acc);
                // Each fragment contributes (block_len - 24) bytes of data
                // section to the concatenated stream.
                acc = acc.saturating_add(block_len.saturating_sub(24));
            }
            let dl_id = self.next_id("dl");
            let dl_block = DataListBlock::new_variable(sd_positions, virtual_offsets);
            let dl_bytes = dl_block.to_bytes()?;
            self.write_block_with_id(&dl_bytes, &dl_id)
        }
    }

    /// Write `payload` as one ##SD block.
    pub(super) fn write_signal_block(&mut self, payload: &[u8], sd_id: &str) -> Result<u64, MdfError> {
        let header = BlockHeader {
            id: "##SD".to_string(),
            reserved0: 0,
            block_len: 24 + payload.len() as u64,
            links_nr: 0,
        };
        let position = self.write_block_with_id(&header.to_bytes()?, sd_id)?;
        self.write_bytes(payload)?;
        Ok(position)
    }
}
