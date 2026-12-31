// Making records readable while the file is being written
//
// A reader, or a crash, may come at any instant. So nothing in the file may
// refer to bytes that are not there yet: publishing first writes out the
// records and the lists of their blocks, and only then changes the lengths,
// links and counts through which a reader gets to them.
use super::data::{CG_CYCLE_COUNT, NO_BLOCK};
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
    /// path. From then on, every full block, `finish_data_block` and `finalize`
    /// force the data onto the disk, too, before they change what leads to it.
    ///
    /// Without this call, records become readable at every full block (4 MB of
    /// a group's records). Before `init_mdf_file` there is nothing to write.
    /// Flush soon after the start and regularly from then on: with several
    /// groups, [`repair_file`](crate::repair_file) often cannot tell whose the
    /// records after the last flush are.
    ///
    /// With [`set_compression`](Self::set_compression) it waits for the
    /// compression. What is in memory becomes a block of its own, so flushing
    /// often makes the file larger.
    pub fn flush(&mut self, sync: bool) -> Result<(), MdfError> {
        self.sync_used |= sync;
        // Groups that could not be finished have records, too.
        let finished = self.finish_unfinished();
        let mut written = Ok(());
        if self.compressor.is_some() {
            written = self.submit_pending(None, true).and_then(|()| self.write_compressed());
        }
        // After an error, at least what is written.
        written.and(self.publish(None, sync)).and(finished)?;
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
            self.sync_used |= sync && seconds.is_some();
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        match (seconds, sync) {
            (None, _) => Ok(()),
            _ => Err(MdfError::Unsupported("a flush interval needs a clock".into())),
        }
    }

    /// Try to finish the groups again whose `finish_data_block` failed.
    fn finish_unfinished(&mut self) -> Result<(), MdfError> {
        let mut groups: Vec<(u64, String)> = (self.unfinished_dts.iter())
            .map(|(id, dt)| (dt.order(), id.clone()))
            .collect();
        groups.sort();
        let mut result = Ok(());
        for (_, id) in groups {
            result = result.and(self.finish_data_block(&id));
        }
        result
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
    /// of `current`, a group taken out of `open_dts`. When compressing, those in
    /// written blocks.
    pub(super) fn publish(&mut self, current: Option<&mut OpenDataBlock>, sync: bool) -> Result<(), MdfError> {
        if !self.live {
            return self.write_out();
        }
        self.with_unpublished(current, |writer, streams, blocks| {
            let written = writer.write_streams(streams);
            // What a group cannot write or list keeps only its own records
            // from being readable.
            let mut result = written.and(writer.write_groups(blocks));
            let values_missing = streams.iter().any(|stream| stream.is_pending());
            writer.write_out()?;
            writer.published_at = writer.offset;
            let mut changed = writer.set_held_links()?;
            if values_missing {
                // Any raw record may refer to them.
                return result;
            }
            changed |= writer.link_streams(streams)?;
            for dt in blocks {
                match writer.publish_block(dt) {
                    Ok(published) => changed |= published,
                    Err(e) => result = result.and(Err(e)),
                }
            }
            // Nothing depends on these changes yet: without `sync`, the next
            // write out may take them to the disk.
            if changed && sync {
                writer.write_out()?;
            } else if changed {
                writer.file.flush()?;
            }
            result
        })
    }

    /// Make the values of [`write_signal_data`](Self::write_signal_data)
    /// reachable, not the records.
    pub(super) fn publish_signal_streams(&mut self) -> Result<(), MdfError> {
        if !self.live || self.signal_streams.is_empty() {
            return Ok(());
        }
        self.with_unpublished(None, |writer, streams, _| {
            writer.write_streams(streams)?;
            writer.write_out()?;
            writer.link_streams(streams).map(drop)
        })
    }

    /// Write everything that a publishing needs, but link nothing: the values
    /// and the lists of all groups in `open_dts`.
    pub(super) fn write_pending(&mut self) -> Result<(), MdfError> {
        self.with_unpublished(None, |writer, streams, blocks| {
            writer.write_streams(streams).and(writer.write_groups(blocks))
        })
    }

    /// Before links change, and after the last change: write out everything,
    /// and force it onto the physical disk if `sync` was ever asked for.
    pub(super) fn write_out(&mut self) -> Result<(), MdfError> {
        if !self.sync_used {
            return Ok(self.file.flush()?);
        }
        self.file.sync()?;
        if self.live {
            self.synced_to = self.offset;
        }
        Ok(())
    }

    /// Set the links that waited for a [`write_out`](Self::write_out), which
    /// must come right before. Returns whether there were any.
    pub(super) fn set_held_links(&mut self) -> Result<bool, MdfError> {
        let links = std::mem::take(&mut self.held_links);
        for (i, &(position, address)) in links.iter().enumerate() {
            if let Err(e) = self.update_link(position, address) {
                self.held_links = links[i..].to_vec();
                return Err(e);
            }
        }
        Ok(!links.is_empty())
    }

    /// Run `work` on the streams and groups with something to publish, in the
    /// order they are in the file.
    pub(super) fn with_unpublished(
        &mut self,
        current: Option<&mut OpenDataBlock>,
        work: impl FnOnce(&mut Self, &mut [&mut SignalStream], &mut [&mut OpenDataBlock]) -> Result<(), MdfError>,
    ) -> Result<(), MdfError> {
        let mut open = std::mem::take(&mut self.open_dts);
        let mut signals = std::mem::take(&mut self.signal_streams);
        let mut blocks: Vec<&mut OpenDataBlock> = (open.values_mut().chain(current))
            .filter(|dt| dt.records() != dt.published_records || dt.has_pending_text())
            .collect();
        blocks.sort_by_key(|dt| dt.order());
        let mut streams: Vec<&mut SignalStream> = signals.values_mut().collect();
        streams.sort_by_key(|stream| stream.link());
        let start = self.offset;
        let result = work(self, &mut streams, &mut blocks);
        if self.offset > start {
            self.appended = start..self.offset;
        }
        self.open_dts = open;
        self.signal_streams = signals;
        result
    }

    fn write_streams(&mut self, streams: &mut [&mut SignalStream]) -> Result<(), MdfError> {
        streams.iter_mut().try_for_each(|stream| self.write_stream(stream))
    }

    /// Write the kept values of `stream` and the list of their block.
    fn write_stream(&mut self, stream: &mut SignalStream) -> Result<(), MdfError> {
        self.write_signal_entries(stream)?;
        let Some(chain) = stream.chain() else {
            return Ok(());
        };
        self.claim_written(chain);
        self.list_blocks(chain, chain.positions.len())
    }

    /// [`write_stream`](Self::write_stream) for the channels of `dt`.
    pub(super) fn write_text(&mut self, dt: &mut OpenDataBlock) -> Result<(), MdfError> {
        (dt.signals.iter_mut().flatten()).try_for_each(|stream| self.write_stream(stream))
    }

    fn write_groups(&mut self, blocks: &mut [&mut OpenDataBlock]) -> Result<(), MdfError> {
        let mut result = Ok(());
        for dt in blocks {
            self.claim_written(&mut dt.data);
            let mut count = dt.data.positions.len();
            if dt.has_text && dt.buffer.is_none() && dt.record_count == 0 {
                // Not the block that the next records go to.
                count -= 1;
            }
            let written = (self.write_text(dt)).and_then(|()| self.list_blocks(&mut dt.data, count));
            result = result.and(written);
        }
        result
    }

    /// Write the list of those of the first `count` blocks of `chain` that no
    /// list names yet. A first block that is still alone needs none.
    pub(super) fn list_blocks(&mut self, chain: &mut BlockChain, count: usize) -> Result<(), MdfError> {
        if chain.listed >= count {
            return Ok(());
        }
        if let [only] = chain.positions[..count] {
            chain.unlinked = Some((chain.link, only));
        } else {
            let list = self.write_list(chain, count, None)?;
            self.append_to_chain(chain, list)?;
        }
        chain.listed = count;
        Ok(())
    }

    /// Write a `##DL` block with those of the first `count` blocks of `chain`
    /// that no list names yet. With `next`, it also names a block that starts
    /// directly after it, with the data from that offset on.
    pub(super) fn write_list(&mut self, chain: &BlockChain, count: usize, next: Option<u64>) -> Result<u64, MdfError> {
        let first = match chain.last_list {
            Some(_) => chain.listed,
            None => 0,
        };
        let mut positions = chain.positions[first..count].to_vec();
        let mut offsets = chain.offsets[first..count].to_vec();
        if let Some(offset) = next {
            positions.push(0);
            offsets.push(offset);
        }
        let mut list = DataListBlock::new_variable(positions, offsets);
        if next.is_some()
            && let Some(position) = list.data_links.last_mut()
        {
            // The length of a list is a multiple of 8.
            *position = self.offset.next_multiple_of(8) + list.header.block_len;
        }
        self.write_block(&list.to_bytes()?)
    }

    /// Continue `chain` with the `##DL` block at `list`. A reader gets there
    /// once the records are published.
    pub(super) fn append_to_chain(&mut self, chain: &mut BlockChain, list: u64) -> Result<(), MdfError> {
        match (chain.last_list, chain.unlinked) {
            // Instead of a first block, if that is not linked yet.
            (None, _) => {
                let head = self.write_list_head(chain, list, false)?;
                chain.unlinked = Some((chain.link, head));
            }
            (Some(last), None) => chain.unlinked = Some((last + DL_NEXT_LINK, list)),
            (Some(last), Some(_)) => self.patch_unlinked(last + DL_NEXT_LINK, list)?,
        }
        chain.last_list = Some(list);
        Ok(())
    }

    /// Lead readers to the listed blocks of `chain`, which are all in the file.
    fn link_chain(&mut self, chain: &mut BlockChain) -> Result<bool, MdfError> {
        let unlinked = chain.unlinked;
        if let Some((link, address)) = unlinked {
            self.update_link(link, address)?;
            chain.unlinked = None;
        }
        chain.reachable = chain.listed;
        Ok(unlinked.is_some())
    }

    fn link_streams(&mut self, streams: &mut [&mut SignalStream]) -> Result<bool, MdfError> {
        let mut changed = false;
        for chain in streams.iter_mut().filter_map(|stream| stream.chain()) {
            changed |= self.link_chain(chain)?;
        }
        Ok(changed)
    }

    /// Make the lengths in the headers of the first `count` blocks right. All
    /// but two got theirs when they were closed.
    pub(super) fn patch_lengths(&mut self, dt: &OpenDataBlock, count: usize) -> Result<(), MdfError> {
        let first = dt.data.reachable.saturating_sub(1);
        self.update_link(dt.data.positions[first] + 8, dt.length_of(first))?;
        if count - 1 > first {
            self.update_link(dt.data.positions[count - 1] + 8, dt.length_of(count - 1))?;
        }
        Ok(())
    }

    /// Note that a reader reaches the last block in the file, if that is the
    /// last one of `dt`.
    pub(super) fn reach_tail(&mut self, dt: &OpenDataBlock) {
        let index = dt.data.positions.len().wrapping_sub(1);
        if let Some(tail) = &mut self.tail
            && dt.data.positions.get(index) == Some(&tail.position)
            && dt.data.reachable > index
            && dt.record_size > 0
        {
            tail.length = dt.length_of(index);
            tail.reachable = Some(ReachableRecords {
                cg_position: dt.cg_position,
                before: dt.data.offsets[index] / dt.record_size as u64,
                record_size: dt.record_size as u64,
            });
        }
    }

    /// Lead readers to the listed blocks of `dt`, whose bytes are all in the
    /// file. Returns whether anything changed.
    fn publish_block(&mut self, dt: &mut OpenDataBlock) -> Result<bool, MdfError> {
        let listed = dt.data.listed;
        let records = match dt.data.offsets.get(listed) {
            Some(&end) => end / dt.record_size as u64,
            // The records in the buffer are not in a block yet.
            None if dt.buffer.is_some() => dt.total_record_count,
            None => dt.records(),
        };
        if records == dt.published_records || dt.has_pending_text() {
            return Ok(false);
        }
        // The values that the records refer to come first.
        for chain in dt.signals.iter_mut().flatten().filter_map(SignalStream::chain) {
            self.link_chain(chain)?;
        }
        if dt.buffer.is_none() {
            self.patch_lengths(dt, listed)?;
        }
        self.link_chain(&mut dt.data)?;
        self.update_link(dt.cg_position + CG_CYCLE_COUNT, records)?;
        dt.published_records = records;
        self.reach_tail(dt);
        if dt.has_text && listed == dt.data.positions.len() {
            dt.start_pos = NO_BLOCK;
        }
        Ok(true)
    }
}

impl BlockChain {
    pub(super) fn new(link: u64, zip_type: Option<u8>) -> Self {
        BlockChain {
            link,
            zip_type,
            positions: Vec::new(),
            offsets: Vec::new(),
            listed: 0,
            last_list: None,
            unlinked: None,
            reachable: 0,
        }
    }

    pub(super) fn is_listed(&self) -> bool {
        self.listed == self.positions.len()
    }
}

impl OpenDataBlock {
    /// Whether values of written records are not in a listed block yet.
    fn has_pending_text(&self) -> bool {
        self.signals.iter().flatten().any(SignalStream::is_pending)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::{DecodedValue, Mdf, ReadOptions, repair_file};
    use std::cell::RefCell;
    use std::rc::Rc;

    enum Operation {
        Write(u64, Vec<u8>),
        Sync,
    }

    /// Notes everything that is written and when it is forced onto the disk.
    #[derive(Clone, Default)]
    struct Disk(Rc<RefCell<Vec<Operation>>>);

    impl io::Backend for Disk {
        fn write_at(&mut self, position: u64, bytes: &[u8]) -> std::io::Result<()> {
            self.0.borrow_mut().push(Operation::Write(position, bytes.to_vec()));
            Ok(())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }

        fn sync(&mut self) -> std::io::Result<()> {
            self.0.borrow_mut().push(Operation::Sync);
            Ok(())
        }
    }

    /// The file after a power cut behind `operations`: of what was written
    /// since the last sync, only the writes that `kept` picks are there.
    fn after_power_cut(operations: &[Operation], mut kept: impl FnMut() -> bool) -> Vec<u8> {
        let synced = operations
            .iter()
            .rposition(|o| matches!(o, Operation::Sync))
            .unwrap_or(0);
        let mut file = Vec::new();
        for (i, operation) in operations.iter().enumerate() {
            if let Operation::Write(position, bytes) = operation
                && (i < synced || kept())
            {
                let start = *position as usize;
                file.resize(file.len().max(start + bytes.len()), 0);
                file[start..start + bytes.len()].copy_from_slice(bytes);
            }
        }
        file
    }

    fn write(writer: &mut MdfWriter, ids: &[String], rows: std::ops::Range<usize>) {
        for row in rows {
            for id in ids {
                let mut record = vec![DecodedValue::Float(row as f64 + 1.0)];
                if id == &ids[1] {
                    record.push(DecodedValue::String(format!("text {row}")));
                }
                writer.write_record(id, &record).unwrap();
            }
        }
    }

    /// The records of every group, of which the first `right` must be right.
    fn check(path: &str, right: usize) -> Vec<usize> {
        let mdf = Mdf::from_file(path).unwrap();
        let of = |group: usize| ReadOptions {
            group: group.into(),
            ..Default::default()
        };
        let mut counts = Vec::new();
        for group in 0..3 {
            let times = mdf.values("t", &of(group)).unwrap();
            assert!(
                times.len() >= right,
                "group {group}: {} of {right} records",
                times.len()
            );
            assert!((0..right).all(|row| times[row] == row as f64 + 1.0), "group {group}");
            counts.push(times.len());
        }
        let texts = mdf.read("text", &of(1)).unwrap().values;
        for (row, text) in texts.iter().enumerate().take(right) {
            assert_eq!(*text, Some(DecodedValue::String(format!("text {row}"))));
        }
        counts
    }

    #[test]
    fn a_power_cut_takes_no_synced_records_and_marks_no_incomplete_file() {
        const SYNCED: usize = 12;
        const ALL: usize = 18;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        let (cut, repaired) = (path("cut.mf4"), path("repaired.mf4"));
        let mut seed = 1u64;
        for (compressed, by_interval) in [(false, false), (true, false), (false, true)] {
            let disk = Disk::default();
            let mut writer = MdfWriter::with_backend(disk.clone());
            writer.init_mdf_file().unwrap();
            writer.set_compression(compressed).unwrap();
            let ids: Vec<String> = (0..3)
                .map(|group| {
                    let id = writer.add_channel_group(None).unwrap();
                    writer.add_time_channel(&id, "t").unwrap();
                    if group == 1 {
                        writer.add_string_channel(&id, "text").unwrap();
                    }
                    id
                })
                .collect();
            for id in &ids {
                writer.start_data_block(id).unwrap();
            }
            write(&mut writer, &ids, 0..SYNCED / 2);
            writer.flush(!by_interval).unwrap();
            if by_interval {
                writer.set_flush_interval(Some(0.0), true).unwrap();
            }
            write(&mut writer, &ids, SYNCED / 2..SYNCED);
            if by_interval {
                writer.set_flush_interval(None, false).unwrap();
            } else {
                writer.flush(true).unwrap();
            }
            let synced = disk.0.borrow().len();
            // Publishing without `sync`, as at every full block.
            write(&mut writer, &ids, SYNCED..ALL - 3);
            writer.flush(false).unwrap();
            write(&mut writer, &ids, ALL - 3..ALL);
            writer.finalize().unwrap();

            let operations = disk.0.borrow();
            assert!(matches!(operations.last(), Some(Operation::Sync)));
            for end in synced..=operations.len() {
                for round in [0, 2, 4, 7] {
                    let file = after_power_cut(&operations[..end], || {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        (seed >> 33) % 8 >= round
                    });
                    std::fs::write(&cut, &file).unwrap();
                    if file.starts_with(b"MDF     ") {
                        assert_eq!(check(&cut, ALL), [ALL; 3]);
                    } else {
                        repair_file(&cut, &repaired).unwrap_or_else(|e| panic!("operation {end}: {e}"));
                        check(&repaired, SYNCED);
                    }
                }
            }
        }
    }

    /// What is added to a synced recording may get lost in a power cut, but nothing else with it:
    /// no link that reached the disk leads to a block that did not.
    #[test]
    fn a_power_cut_while_metadata_is_added_takes_no_synced_records() {
        const SYNCED: usize = 6;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        let (cut, repaired) = (path("cut.mf4"), path("repaired.mf4"));
        let mut seed = 1u64;
        for compressed in [false, true] {
            let disk = Disk::default();
            let mut writer = MdfWriter::with_backend(disk.clone());
            writer.init_mdf_file().unwrap();
            writer.set_compression(compressed).unwrap();
            let ids: Vec<String> = (0..3)
                .map(|group| {
                    let id = writer.add_channel_group(None).unwrap();
                    writer.add_time_channel(&id, "t").unwrap();
                    if group == 1 {
                        writer.add_string_channel(&id, "text").unwrap();
                    }
                    id
                })
                .collect();
            for id in &ids {
                writer.start_data_block(id).unwrap();
            }
            write(&mut writer, &ids, 0..SYNCED);
            let idle = writer.add_channel_group(Some("idle")).unwrap();
            let channel = writer.add_time_channel(&idle, "t").unwrap();
            writer.start_data_block(&idle).unwrap();
            writer.flush(true).unwrap();
            let synced = disk.0.borrow().len();

            // A group that is synced before it is started, and one that is not.
            let early = writer.add_channel_group(Some("early")).unwrap();
            writer.add_time_channel(&early, "t").unwrap();
            writer.set_channel_group_comment(&ids[0], "a comment").unwrap();
            writer.add_linear_conversion(&channel, 1.0, 2.0).unwrap();
            for name in ["a.dbc", "b.dbc"] {
                writer.add_attachment(name, b"data", None, None, false).unwrap();
            }
            write(&mut writer, &ids, SYNCED..SYNCED + 2);
            writer.flush(true).unwrap();
            writer.start_data_block(&early).unwrap();
            let late = writer.add_channel_group(Some("late")).unwrap();
            writer.add_time_channel(&late, "t").unwrap();
            writer.start_data_block(&late).unwrap();
            for id in [&early, &late, &idle] {
                writer.write_record(id, &[DecodedValue::Float(1.0)]).unwrap();
            }
            write(&mut writer, &ids, SYNCED + 2..SYNCED + 4);
            writer.flush(false).unwrap();
            writer.finalize().unwrap();

            let operations = disk.0.borrow();
            for end in synced..=operations.len() {
                for round in [0, 2, 4, 7] {
                    let file = after_power_cut(&operations[..end], || {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        (seed >> 33) % 8 >= round
                    });
                    std::fs::write(&cut, &file).unwrap();
                    if file.starts_with(b"MDF     ") {
                        assert_eq!(check(&cut, SYNCED + 4), [SYNCED + 4; 3]);
                        let mdf = Mdf::from_file(&cut).unwrap();
                        assert_eq!(mdf.groups().unwrap().len(), 6);
                        assert_eq!(mdf.attachments().unwrap().len(), 2);
                        assert_eq!(mdf.values("t", &ReadOptions::new().group("idle")).unwrap(), [3.0]);
                    } else {
                        repair_file(&cut, &repaired).unwrap_or_else(|e| panic!("operation {end}: {e}"));
                        check(&repaired, SYNCED);
                        let groups = Mdf::from_file(&repaired).unwrap().groups().unwrap();
                        assert!(
                            (groups.iter())
                                .all(|group| group.channel_names.iter().all(|name| name == "t" || name == "text")),
                            "operation {end}: {groups:?}"
                        );
                    }
                }
            }
        }
    }

    /// Of the writes that no sync separates from the mark, any may be missing: the file with the
    /// mark must be complete without each of them.
    #[test]
    fn the_mark_of_a_finished_file_reaches_the_disk_last() {
        let disk = Disk::default();
        let mut writer = MdfWriter::with_backend(disk.clone());
        writer.init_mdf_file().unwrap();
        let ids: Vec<String> = (0..3)
            .map(|group| {
                let id = writer.add_channel_group(None).unwrap();
                writer.add_time_channel(&id, "t").unwrap();
                if group == 1 {
                    writer.add_string_channel(&id, "text").unwrap();
                }
                id
            })
            .collect();
        for id in &ids {
            writer.start_data_block(id).unwrap();
        }
        write(&mut writer, &ids, 0..6);
        writer.flush(true).unwrap();
        write(&mut writer, &ids, 6..12);
        writer.finalize().unwrap();

        let operations = disk.0.borrow();
        let is_mark = |o: &Operation| matches!(o, Operation::Write(0, bytes) if bytes.starts_with(b"MDF     "));
        let mark = operations.iter().position(is_mark).unwrap();
        assert!(
            matches!(operations[mark - 1], Operation::Sync),
            "no sync before the mark"
        );
        assert!(
            operations[mark..].iter().any(|o| matches!(o, Operation::Sync)),
            "no sync after the mark"
        );
    }

    /// Records behind the last flush get counted when another group's block follows them. After a
    /// power cut the count must not cover records that never reached the disk.
    #[test]
    fn records_reach_the_disk_before_they_are_counted() {
        let disk = Disk::default();
        let mut writer = MdfWriter::with_backend(disk.clone());
        writer.init_mdf_file().unwrap();
        let ids = [(); 2].map(|()| {
            let id = writer.add_channel_group(None).unwrap();
            writer.add_time_channel(&id, "t").unwrap();
            id
        });
        for id in &ids {
            writer.start_data_block(id).unwrap();
        }
        writer.write_record(&ids[0], &[DecodedValue::Float(1.0)]).unwrap();
        writer.flush(true).unwrap();
        let count = writer.open_dts[&ids[0]].cg_position + CG_CYCLE_COUNT;
        let start = disk.0.borrow().len();
        writer.write_record(&ids[0], &[DecodedValue::Float(2.0)]).unwrap();
        writer.write_record(&ids[1], &[DecodedValue::Float(1.0)]).unwrap();

        let operations = &disk.0.borrow()[start..];
        let find = |wanted: &dyn Fn(&Operation) -> bool| operations.iter().position(wanted);
        let record = find(&|o| matches!(o, Operation::Write(_, b) if **b == 2f64.to_le_bytes())).unwrap();
        let sync = find(&|o| matches!(o, Operation::Sync));
        let counted = find(&|o| matches!(o, Operation::Write(at, _) if *at == count)).unwrap();
        assert!(
            sync.is_some_and(|sync| record < sync && sync < counted),
            "counted before the sync"
        );
    }
}
