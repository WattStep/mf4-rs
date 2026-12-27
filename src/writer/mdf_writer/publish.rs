// Making records readable while the file is being written
//
// A reader, or a crash, may come at any instant. So nothing in the file may
// refer to bytes that are not there yet: publishing first writes out the
// records and the lists of their blocks, and only then changes the lengths,
// links and counts through which a reader gets to them.
use super::data::{CG_CYCLE_COUNT, DG_DATA_LINK};
use super::*;
use crate::blocks::data_list_block::DataListBlock;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant};

/// Offset of `dl_dl_next` in a `##DL` block.
const DL_NEXT_LINK: u64 = 24;

/// When to flush during a write call.
#[cfg(not(target_arch = "wasm32"))]
pub(super) struct FlushTimer {
    interval: Duration,
    sync: bool,
    last: Instant,
}

impl MdfWriter {
    /// Write out everything and make every record written so far readable for
    /// programs that open unfinalized files. The file stays marked as
    /// unfinalized until [`finalize`](Self::finalize).
    ///
    /// This protects the records against a crash of this program. With `sync`
    /// they are also forced onto the physical disk, against a power cut; that
    /// is much slower, and only possible for a writer that was created with a
    /// path.
    ///
    /// Without this call, records become readable at every full block (4 MB of
    /// a group's records). Before `init_mdf_file` there is nothing to write.
    pub fn flush(&mut self, sync: bool) -> Result<(), MdfError> {
        self.publish(None, sync)?;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(timer) = &mut self.flush_timer {
            timer.last = Instant::now();
        }
        Ok(())
    }

    /// [`flush`](Self::flush) at the end of every write call that finds that
    /// `seconds` have passed since the last flush; 0 flushes at every write
    /// call. `None`, the default, turns this off.
    ///
    /// There is no timer: the last records before a pause wait for the next
    /// write call or `flush`. An error of such a flush is returned by the write
    /// call, whose records are written nevertheless.
    ///
    /// Not available on `wasm32-unknown-unknown`, which has no clock: any
    /// `seconds` are refused there.
    pub fn set_flush_interval(&mut self, seconds: Option<f64>, sync: bool) -> Result<(), MdfError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let timer = |seconds| {
                let interval = Duration::try_from_secs_f64(seconds)
                    .map_err(|e| MdfError::InvalidArgument(format!("flush interval of {seconds} seconds: {e}")))?;
                Ok::<_, MdfError>(FlushTimer {
                    interval,
                    sync,
                    last: Instant::now(),
                })
            };
            self.flush_timer = seconds.map(timer).transpose()?;
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        match (seconds, sync) {
            (None, _) => Ok(()),
            _ => Err(MdfError::Unsupported("a flush interval needs a clock".into())),
        }
    }

    /// Called at the end of every write.
    #[inline]
    pub(super) fn flush_if_due(&mut self) -> Result<(), MdfError> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(timer) = &self.flush_timer
            && timer.last.elapsed() >= timer.interval
        {
            return self.flush(timer.sync);
        }
        Ok(())
    }

    /// Make all records written so far reachable: those of the open groups and
    /// of `current`, a group taken out of `open_dts`.
    pub(super) fn publish(&mut self, current: Option<&mut OpenDataBlock>, sync: bool) -> Result<(), MdfError> {
        self.with_open_blocks(current, |writer, blocks| {
            // Lists that cannot be written keep only their own blocks unread.
            let listed = writer.list_blocks(blocks);
            writer.write_out(sync)?;
            writer.published_at = writer.offset;
            let mut changed = false;
            let mut result = listed;
            for dt in blocks {
                match writer.publish_block(dt) {
                    Ok(published) => changed |= published,
                    Err(e) => result = result.and(Err(e)),
                }
            }
            if changed {
                writer.write_out(sync)?;
            }
            result
        })
    }

    /// Write the lists that the open groups still need, but do not link them.
    pub(super) fn list_open_blocks(&mut self) -> Result<(), MdfError> {
        self.with_open_blocks(None, |writer, blocks| writer.list_blocks(blocks))
    }

    fn write_out(&mut self, sync: bool) -> Result<(), MdfError> {
        Ok(if sync { self.file.sync() } else { self.file.flush() }?)
    }

    /// Run `work` on the groups with unpublished records, in the order they
    /// were started: none when nothing is to be published.
    fn with_open_blocks(
        &mut self,
        current: Option<&mut OpenDataBlock>,
        work: impl FnOnce(&mut Self, &mut [&mut OpenDataBlock]) -> Result<(), MdfError>,
    ) -> Result<(), MdfError> {
        let mut open = std::mem::take(&mut self.open_dts);
        let mut blocks: Vec<&mut OpenDataBlock> = (open.values_mut().chain(current))
            .filter(|dt| self.live && dt.records() != dt.published.records)
            .collect();
        blocks.sort_by_key(|dt| dt.dt_positions[0]);
        let result = work(self, &mut blocks);
        self.open_dts = open;
        result
    }

    fn list_blocks(&mut self, blocks: &mut [&mut OpenDataBlock]) -> Result<(), MdfError> {
        let start = self.offset;
        let mut result = Ok(());
        for dt in blocks {
            if dt.dt_positions.len() > dt.published.listed {
                let listed = self.write_list(dt, false).and_then(|list| {
                    self.append_to_chain(dt, list)?;
                    dt.published.listed = dt.dt_positions.len();
                    Ok(())
                });
                result = result.and(listed);
            }
        }
        if self.offset > start {
            self.appended_lists = start..self.offset;
        }
        result
    }

    /// Write a `##DL` block with the blocks of `dt` that no list names yet and,
    /// if `and_next`, the one whose header is written directly after it.
    pub(super) fn write_list(&mut self, dt: &OpenDataBlock, and_next: bool) -> Result<u64, MdfError> {
        let first = match dt.published.last_list {
            Some(_) => dt.published.listed,
            None => 0,
        };
        let mut positions = dt.dt_positions[first..].to_vec();
        let mut offsets = dt.dt_offsets[first..].to_vec();
        if and_next {
            positions.push(0);
            offsets.push(dt.data_len());
        }
        let mut list = DataListBlock::new_variable(positions, offsets);
        if and_next && let Some(next) = list.data_links.last_mut() {
            // The length of a list is a multiple of 8.
            *next = self.offset.next_multiple_of(8) + list.header.block_len;
        }
        self.write_block(&list.to_bytes()?)
    }

    /// Continue the chain of `dt` with the `##DL` block at `list`. A reader
    /// gets there once the records are published.
    pub(super) fn append_to_chain(&mut self, dt: &mut OpenDataBlock, list: u64) -> Result<(), MdfError> {
        let link = match dt.published.last_list {
            Some(last) => last + DL_NEXT_LINK,
            None => dt.dg_position + DG_DATA_LINK,
        };
        match dt.published.unlinked {
            Some(_) => self.patch_unlinked(link, list)?,
            None => dt.published.unlinked = Some((link, list)),
        }
        dt.published.last_list = Some(list);
        Ok(())
    }

    /// Make the lengths in the headers of the first `count` blocks right. All
    /// but two got theirs when they were closed.
    pub(super) fn patch_lengths(&mut self, dt: &OpenDataBlock, count: usize) -> Result<(), MdfError> {
        let first = dt.published.reachable - 1;
        self.update_link(dt.dt_positions[first] + 8, dt.length_of(first))?;
        if count - 1 > first {
            self.update_link(dt.dt_positions[count - 1] + 8, dt.length_of(count - 1))?;
        }
        Ok(())
    }

    /// Lead readers to the listed blocks of `dt`, whose bytes are all in the
    /// file. Returns whether anything changed.
    fn publish_block(&mut self, dt: &mut OpenDataBlock) -> Result<bool, MdfError> {
        let listed = dt.published.listed;
        let records = match dt.dt_offsets.get(listed) {
            Some(&end) => end / dt.record_size as u64,
            None => dt.records(),
        };
        if records == dt.published.records {
            return Ok(false);
        }
        self.patch_lengths(dt, listed)?;
        if let Some((link, list)) = dt.published.unlinked {
            self.update_link(link, list)?;
            dt.published.unlinked = None;
        }
        dt.published.reachable = listed;
        self.update_link(dt.cg_position + CG_CYCLE_COUNT, records)?;
        dt.published.records = records;
        Ok(true)
    }
}
