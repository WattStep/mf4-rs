// Compressing data while writing
//
// With compression on, the records of a group are collected in memory. A full
// buffer goes to a worker thread, which makes a ##DZ block of it. The writing
// thread puts the finished blocks into the file, in the order in which it gave
// them away. So whatever a block needs (the values its records refer to) is in
// the file before it, if it was submitted before it.
//
// Only writing a block gives it an address. `Compressor::written` keeps the
// addresses until the block's `BlockChain` asks for them.
use super::data::{MAX_DT_BLOCK_SIZE, text_is_due};
use super::*;
use crate::blocks::common::BlockHeader;
use crate::blocks::dz_block::{self, HeaderListBlock, ZIP_TYPE_DEFLATE, ZIP_TYPE_TRANSPOSE_DEFLATE};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

/// Most threads that compress. Each needs up to 8 MB of its own.
#[cfg(not(target_arch = "wasm32"))]
const MAX_WORKERS: usize = 4;

/// Data that may wait for compression or for being written, per thread. With 4
/// threads that is 32 MB, or one larger block. Together with the threads' own
/// memory the writer uses at most 64 MB, and up to 4 MB per open group.
const QUEUED_PER_WORKER: usize = 2 * MAX_DT_BLOCK_SIZE;

/// The data of one block and how to compress it.
struct Job {
    data: Vec<u8>,
    /// The kind of block it replaces.
    kind: [u8; 2],
    /// Columns of the transposition.
    columns: Option<u32>,
}

fn encode(job: &Job) -> Vec<u8> {
    dz_block::encode(job.kind, &job.data, job.columns)
}

/// Threads that compress. They never touch the file.
struct Pool {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    work: fn(&Job) -> Vec<u8>,
}

struct Shared {
    jobs: Mutex<Jobs>,
    changed: Condvar,
}

struct Jobs {
    waiting: VecDeque<(Job, Sender<Vec<u8>>)>,
    closed: bool,
}

impl Shared {
    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Pool {
    /// With fewer threads than asked for, even none, if they cannot be started.
    fn new(threads: usize, work: fn(&Job) -> Vec<u8>) -> Self {
        let shared = Arc::new(Shared {
            jobs: Mutex::new(Jobs {
                waiting: VecDeque::new(),
                closed: false,
            }),
            changed: Condvar::new(),
        });
        let start = |_| {
            let shared = shared.clone();
            let worker = std::thread::Builder::new().name("mf4 compression".into());
            worker.spawn(move || run_jobs(&shared, work)).ok()
        };
        let workers = (0..threads).map_while(start).collect();
        Pool { shared, workers, work }
    }

    /// Compress `job` on a thread, or right here if there is none.
    fn submit(&self, job: Job) -> Receiver<Vec<u8>> {
        let (result, receiver) = channel();
        if self.workers.is_empty() {
            run_job(job, result, self.work);
        } else {
            self.shared.jobs().waiting.push_back((job, result));
            self.shared.changed.notify_one();
        }
        receiver
    }
}

impl Drop for Pool {
    /// What still waits is given up: the writer was dropped, too.
    fn drop(&mut self) {
        let mut jobs = self.shared.jobs();
        jobs.closed = true;
        jobs.waiting.clear();
        drop(jobs);
        self.shared.changed.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn run_jobs(shared: &Shared, work: fn(&Job) -> Vec<u8>) {
    loop {
        let mut jobs = shared.jobs();
        let (job, result) = loop {
            if let Some(job) = jobs.waiting.pop_front() {
                break job;
            }
            if jobs.closed {
                return;
            }
            jobs = shared.changed.wait(jobs).unwrap_or_else(PoisonError::into_inner);
        };
        drop(jobs);
        run_job(job, result, work);
    }
}

/// After a panic `result` is dropped without a block, which the receiver
/// notices. The thread lives on, so no job can wait forever.
fn run_job(job: Job, result: Sender<Vec<u8>>, work: fn(&Job) -> Vec<u8>) {
    let block = catch_unwind(AssertUnwindSafe(|| work(&job)));
    drop(job);
    if let Ok(block) = block {
        let _ = result.send(block);
    }
}

/// Threads to start: none on `wasm32`, where the caller compresses.
fn worker_count() -> usize {
    #[cfg(target_arch = "wasm32")]
    return 0;
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::available_parallelism().map_or(1, |cores| cores.get().min(MAX_WORKERS))
}

/// The blocks that are compressed but not written yet.
#[derive(Default)]
pub(super) struct Compressor {
    /// Started with the first block.
    pool: Option<Pool>,
    /// In the order they must get into the file.
    queue: VecDeque<Queued>,
    /// Uncompressed size of the blocks in `queue`.
    queued_bytes: usize,
    /// Addresses of written blocks that their chain does not know yet, by the
    /// chain's link field.
    written: HashMap<u64, Vec<u64>>,
    /// Whether blocks of records were written since the last publishing.
    unpublished: bool,
}

struct Queued {
    /// The link field of the block's chain.
    link: u64,
    records: bool,
    /// Bytes before compression.
    size: usize,
    block: Compressed,
}

enum Compressed {
    Waiting(Receiver<Vec<u8>>),
    /// Taken from the thread, but writing it failed so far.
    Done(Vec<u8>),
    /// The thread panicked.
    Lost,
}

impl Compressor {
    fn submit(&mut self, link: u64, records: bool, job: Job) {
        let size = job.data.len();
        let pool = self.pool.get_or_insert_with(|| Pool::new(worker_count(), encode));
        self.queued_bytes += size;
        self.queue.push_back(Queued {
            link,
            records,
            size,
            block: Compressed::Waiting(pool.submit(job)),
        });
    }

    fn has_room(&self, size: usize) -> bool {
        let workers = self.pool.as_ref().map_or(1, |pool| pool.workers.len().max(1));
        self.queue.is_empty() || self.queued_bytes + size <= workers * QUEUED_PER_WORKER
    }

    /// Whether [`MdfWriter::collect`] has something to do.
    #[inline]
    pub(super) fn is_due(&mut self) -> bool {
        if self.unpublished {
            return true;
        }
        let Some(next) = self.queue.front_mut() else {
            return false;
        };
        next.poll(false);
        !matches!(next.block, Compressed::Waiting(_))
    }

    /// Take the next block to write, if it is compressed; with `wait`, once it
    /// is.
    fn take_next(&mut self, wait: bool) -> Result<Option<(Queued, Vec<u8>)>, MdfError> {
        let Some(mut next) = self.queue.pop_front() else {
            return Ok(None);
        };
        next.poll(wait);
        match std::mem::replace(&mut next.block, Compressed::Lost) {
            Compressed::Done(block) => return Ok(Some((next, block))),
            waiting => next.block = waiting,
        }
        let lost = matches!(next.block, Compressed::Lost);
        self.queue.push_front(next);
        if lost {
            // For good: no block may be written without those before it.
            return Err(MdfError::BlockSerializationError(
                "compressing a data block failed: its data is lost".into(),
            ));
        }
        Ok(None)
    }
}

impl Queued {
    fn poll(&mut self, wait: bool) {
        if let Compressed::Waiting(result) = &self.block {
            let result = if wait {
                result.recv().map_err(|_| TryRecvError::Disconnected)
            } else {
                result.try_recv()
            };
            match result {
                Ok(block) => self.block = Compressed::Done(block),
                Err(TryRecvError::Disconnected) => self.block = Compressed::Lost,
                Err(TryRecvError::Empty) => {}
            }
        }
    }
}

/// How a chain of blocks with `record_size` bytes per record is compressed.
pub(super) fn record_zip_type(record_size: usize) -> u8 {
    match u32::try_from(record_size) {
        Ok(2..) => ZIP_TYPE_TRANSPOSE_DEFLATE,
        _ => ZIP_TYPE_DEFLATE,
    }
}

impl MdfWriter {
    /// Compress the records and the variable-length values while writing, as
    /// `##DZ` blocks. Off by default. Call it before the first data block is
    /// started; afterwards it is an error.
    ///
    /// Records are collected in memory, up to 4 MB per group, and compressed
    /// on other threads (not on `wasm32`). So a write call returns before its
    /// records are in the file, and an error of writing them is returned by a
    /// later call: another write, [`flush`](Self::flush),
    /// [`finish_data_block`](Self::finish_data_block) or
    /// [`finalize`](Self::finalize). A write that is faster than the
    /// compression waits for it.
    ///
    /// This applies to records and values that are written raw, too.
    pub fn set_compression(&mut self, enabled: bool) -> Result<(), MdfError> {
        if self.data_started {
            return Err(MdfError::InvalidArgument(
                "set_compression must be called before the first start_data_block".into(),
            ));
        }
        self.compressor = enabled.then(Compressor::default);
        Ok(())
    }

    /// Give the pending values and records to the compression: those of all
    /// groups with `all`, otherwise of the groups with variable-length values.
    pub(super) fn submit_pending(&mut self, current: Option<&mut OpenDataBlock>, all: bool) -> Result<(), MdfError> {
        self.with_unpublished(current, |writer, streams, blocks| {
            (streams.iter_mut()).try_for_each(|stream| writer.submit_stream(stream))?;
            (blocks.iter_mut())
                .filter(|dt| all || dt.signals.iter().any(Option::is_some))
                .try_for_each(|dt| writer.submit_records(dt))
        })
    }

    /// Give the records in the buffer of `dt` to the compression, after the
    /// values that they refer to. After an error the rest stays pending.
    pub(super) fn submit_records(&mut self, dt: &mut OpenDataBlock) -> Result<(), MdfError> {
        (dt.signals.iter_mut().flatten()).try_for_each(|stream| self.submit_stream(stream))?;
        if dt.buffer.as_ref().is_none_or(Vec::is_empty) {
            return Ok(());
        }
        if dt.record_buf.is_empty() {
            // Raw records may refer to any of the caller's values.
            let mut signals = std::mem::take(&mut self.signal_streams);
            let mut streams: Vec<&mut SignalStream> = signals.values_mut().collect();
            streams.sort_by_key(|stream| stream.link());
            let submitted = streams.into_iter().try_for_each(|stream| self.submit_stream(stream));
            self.signal_streams = signals;
            submitted?;
        }
        let buffer = dt.buffer.as_mut().expect("checked above");
        self.make_queue_room(buffer.len())?;
        dt.data.offsets.push(dt.total_record_count * dt.record_size as u64);
        dt.total_record_count += std::mem::take(&mut dt.record_count);
        let job = Job {
            data: std::mem::take(buffer),
            kind: *b"DT",
            columns: u32::try_from(dt.record_size).ok(),
        };
        self.submit(dt.data.link, true, job);
        Ok(())
    }

    /// Give the kept entries of `stream` to the compression.
    pub(super) fn submit_stream(&mut self, stream: &mut SignalStream) -> Result<(), MdfError> {
        self.make_queue_room(stream.kept())?;
        let offset = stream.start();
        let data = stream.take_kept();
        self.pending_text -= data.len();
        if let Some(chain) = stream.chain()
            && !data.is_empty()
        {
            chain.offsets.push(offset);
            let link = chain.link;
            let job = Job {
                data,
                kind: *b"SD",
                columns: None,
            };
            self.submit(link, false, job);
        }
        Ok(())
    }

    fn submit(&mut self, link: u64, records: bool, job: Job) {
        let compressor = self.compressor.as_mut().expect("compression is on");
        compressor.submit(link, records, job);
    }

    /// Wait until `size` more bytes may be queued.
    fn make_queue_room(&mut self, size: usize) -> Result<(), MdfError> {
        while (self.compressor.as_ref()).is_some_and(|compressor| !compressor.has_room(size)) {
            self.write_next(true)?;
        }
        Ok(())
    }

    /// Write the next compressed block; without `wait`, only if it is ready.
    /// After an error it stays the next one.
    fn write_next(&mut self, wait: bool) -> Result<bool, MdfError> {
        let Some(compressor) = &mut self.compressor else {
            return Ok(false);
        };
        let Some((mut next, block)) = compressor.take_next(wait)? else {
            return Ok(false);
        };
        let written = self.write_block(&block);
        let compressor = self.compressor.as_mut().expect("checked above");
        match written {
            Ok(position) => {
                compressor.queued_bytes -= next.size;
                compressor.unpublished |= next.records;
                compressor.written.entry(next.link).or_default().push(position);
                Ok(true)
            }
            Err(e) => {
                next.block = Compressed::Done(block);
                compressor.queue.push_front(next);
                Err(e)
            }
        }
    }

    /// Wait for the compression and write all blocks given to it.
    pub(super) fn write_compressed(&mut self) -> Result<(), MdfError> {
        while self.write_next(true)? {}
        Ok(())
    }

    /// Write the blocks that are ready, without waiting, and publish them.
    pub(super) fn collect(&mut self, current: Option<&mut OpenDataBlock>) -> Result<(), MdfError> {
        let written = loop {
            match self.write_next(false) {
                Ok(true) => {}
                Ok(false) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        let publish = (self.compressor.as_mut()).is_some_and(|c| std::mem::take(&mut c.unpublished));
        if publish {
            return written.and(self.publish(current, false));
        }
        written
    }

    /// [`collect`](Self::collect), and make room in the buffer of `dt` for a
    /// record with `text` bytes of variable-length values. The record is
    /// encoded but not written: its values are dropped after an error.
    pub(super) fn make_buffer_room(&mut self, dt: &mut OpenDataBlock, text: usize) -> Result<(), MdfError> {
        let mut submitted = Ok(());
        if text_is_due(self.pending_text, text) {
            submitted = self.submit_pending(Some(dt), false);
        }
        if submitted.is_ok() && dt.room() == 0 {
            submitted = self.submit_records(dt);
        }
        let result = submitted.and(self.collect(Some(dt)));
        if result.is_err() {
            dt.drop_text();
        }
        result
    }

    /// Tell `chain` the addresses of its blocks that were written since.
    pub(super) fn claim_written(&mut self, chain: &mut BlockChain) {
        if let Some(compressor) = &mut self.compressor
            && let Some(positions) = compressor.written.remove(&chain.link)
        {
            chain.positions.extend(positions);
        }
    }

    /// Write the `##HL` block in front of the `##DL` block at `list`, if the
    /// blocks of `chain` are compressed. Returns the address that leads to the
    /// list. `equal` is the list's equal-length flag.
    pub(super) fn write_list_head(&mut self, chain: &BlockChain, list: u64, equal: bool) -> Result<u64, MdfError> {
        let Some(zip_type) = chain.zip_type else {
            return Ok(list);
        };
        let head = HeaderListBlock {
            header: BlockHeader::default(),
            first_dl: list,
            flags: equal.into(),
            zip_type,
        };
        self.write_block(&head.to_bytes()?)
    }
}

impl OpenDataBlock {
    /// Add the record in `record_buf` to the buffer for compression, and keep
    /// its variable-length values.
    pub(super) fn buffer_record(&mut self) {
        if let Some(buffer) = &mut self.buffer {
            reserve(buffer, self.record_buf.len());
            buffer.extend_from_slice(&self.record_buf);
            self.record_count += 1;
            self.keep_text();
        }
    }
}

/// `Vec::reserve`, but the buffer does not grow past the size of a full block
/// unless one record needs more.
#[inline]
pub(super) fn reserve(buffer: &mut Vec<u8>, additional: usize) {
    if buffer.capacity() - buffer.len() < additional {
        let double = buffer.len().min(MAX_DT_BLOCK_SIZE.saturating_sub(buffer.len()));
        buffer.reserve_exact(double.max(additional));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::ColumnData;
    use std::io::Cursor;

    fn job(i: u8, size: usize) -> Job {
        Job {
            data: vec![i; size],
            kind: *b"DT",
            columns: Some(8),
        }
    }

    #[test]
    fn results_belong_to_their_jobs_with_any_number_of_threads() {
        for threads in [0, 1, 4] {
            let pool = Pool::new(threads, encode);
            assert_eq!(pool.workers.len(), threads);
            let results: Vec<_> = (0..20).map(|i| pool.submit(job(i, 1000 * i as usize))).collect();
            for (i, result) in (0..20).zip(results) {
                assert_eq!(result.recv().unwrap(), encode(&job(i, 1000 * i as usize)));
            }
        }
    }

    #[test]
    fn dropping_a_pool_gives_up_what_waits() {
        let pool = Pool::new(1, |job| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            encode(job)
        });
        let results: Vec<_> = (0..200).map(|i| pool.submit(job(i, 10))).collect();
        let start = std::time::Instant::now();
        drop(pool);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        assert!(results.last().unwrap().recv().is_err());
    }

    /// A panic while compressing is an error of every later call, never a hang.
    #[test]
    fn a_panic_in_a_thread_is_an_error() {
        let fails = |job: &Job| {
            assert_ne!(job.data[0], 2, "expected by this test");
            encode(job)
        };
        for threads in [0, 1, 4] {
            let mut w = MdfWriter::new_from_writer(Cursor::new(Vec::new()));
            w.set_compression(true).unwrap();
            w.compressor.as_mut().unwrap().pool = Some(Pool::new(threads, fails));
            w.init_mdf_file().unwrap();
            let g = w.add_channel_group(None).unwrap();
            w.add_int_channel(&g, "v").unwrap();
            w.start_data_block(&g).unwrap();
            w.write_record_u64(&g, &[1]).unwrap();
            w.flush(false).unwrap();
            w.write_record_u64(&g, &[2]).unwrap();
            w.flush(false).unwrap_err();
            w.write_record_u64(&g, &[3]).unwrap_err();
            w.flush(false).unwrap_err();
            assert_eq!(w.open_dts[&g].published_records, 1);
            w.finish_data_block(&g).unwrap_err();
            w.finish_data_block(&g).unwrap_err();
            w.finalize().unwrap_err();
        }
    }

    #[test]
    fn the_queue_is_bounded() {
        let mut w = MdfWriter::new_from_writer(Cursor::new(Vec::new()));
        w.set_compression(true).unwrap();
        w.compressor.as_mut().unwrap().pool = Some(Pool::new(2, encode));
        w.init_mdf_file().unwrap();
        let g = w.add_channel_group(None).unwrap();
        w.add_int_channel(&g, "v").unwrap();
        w.start_data_block(&g).unwrap();
        let rows: Vec<u64> = (0..MAX_DT_BLOCK_SIZE as u64 / 8).collect();
        for _ in 0..20 {
            w.write_columns(&g, &[ColumnData::U64(&rows)]).unwrap();
            assert!(w.compressor.as_ref().unwrap().queued_bytes <= 2 * QUEUED_PER_WORKER);
            assert!(w.open_dts[&g].buffer.as_ref().unwrap().capacity() <= MAX_DT_BLOCK_SIZE);
        }
        w.finalize().unwrap();
    }

    #[test]
    fn a_buffer_grows_to_a_full_block_at_most() {
        let mut buffer = Vec::new();
        for _ in 0..(MAX_DT_BLOCK_SIZE - 24) / 1000 {
            reserve(&mut buffer, 1000);
            buffer.extend_from_slice(&[0; 1000]);
        }
        assert!(buffer.capacity() <= MAX_DT_BLOCK_SIZE);
        reserve(&mut buffer, 3 * MAX_DT_BLOCK_SIZE);
        assert!(buffer.capacity() >= 4 * MAX_DT_BLOCK_SIZE - 1000);
    }
}
