//! What is corrected in memory of a file that was not finalized, so that it
//! reads like the file that `repair_file` makes of it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::blocks::identification_block::FINALIZED_ID;
use crate::error::MdfError;
use crate::io::{ByteRangeReader, slice_range};
use crate::parsing::interleaved::Interleaved;
use crate::parsing::unfinished::{Changes, plan};

/// The parts that a private copy of the file cannot hold. Links, lengths,
/// counts and the mark of a finished file are changed in the copy itself.
#[derive(Debug)]
pub(crate) struct Correction {
    /// Blocks that are not in the file, as if they lay behind its first
    /// `kept` bytes.
    appended: Vec<u8>,
    kept: u64,
    /// What the changed bytes were, by position.
    replaced: Vec<(u64, Vec<u8>)>,
    /// Data blocks whose header in the file states another length.
    resized: HashSet<u64>,
    /// Compressed blocks of which a part is not used: the address in
    /// `appended`, and that in the file.
    shortened: HashMap<u64, u64>,
    /// Where the records of each unsorted data group are, by its address.
    places: HashMap<u64, Arc<Interleaved>>,
}

impl Correction {
    /// Complete the unfinalized file `data`, a private copy. `None` if there
    /// is nothing to do.
    pub(crate) fn apply(data: &mut [u8]) -> Result<Option<Self>, MdfError> {
        let changes = plan(data)?.changes;
        changes.map(|changes| Self::make(changes, data)).transpose()
    }

    /// Make the `changes` that were planned for `data` in this copy of it.
    pub(crate) fn make(changes: Changes, data: &mut [u8]) -> Result<Self, MdfError> {
        let mut replaced = Vec::with_capacity(changes.patches.len());
        // As the repair, the mark that the file is finished comes last.
        let mark = [(60, vec![0; 4]), (0, FINALIZED_ID.into())];
        for (position, bytes) in changes.patches.iter().chain(&mark) {
            let place = usize::try_from(*position).ok();
            let place = place.and_then(|at| data.get_mut(at..at.checked_add(bytes.len())?));
            let place = place.ok_or_else(|| MdfError::too_short(0, *position))?;
            replaced.push((*position, place.to_vec()));
            place.copy_from_slice(bytes);
        }
        Ok(Correction {
            appended: changes.appended,
            kept: changes.kept,
            replaced,
            resized: changes.resized,
            shortened: changes.shortened,
            places: (changes.places.into_iter())
                .map(|(addr, places)| (addr, Arc::new(places)))
                .collect(),
        })
    }

    /// A copy of the bytes of the file as they are.
    pub(crate) fn undone(&self, data: &[u8]) -> Vec<u8> {
        let mut data = data.to_vec();
        // The last change of a byte is undone first.
        for (position, bytes) in self.replaced.iter().rev() {
            data[*position as usize..][..bytes.len()].copy_from_slice(bytes);
        }
        data
    }

    /// Where the records of the unsorted data group at `addr` are.
    pub(crate) fn places(&self, addr: u64) -> Option<Arc<Interleaved>> {
        self.places.get(&addr).cloned()
    }

    /// Whether the data block at `addr` has another length than the file says.
    pub(crate) fn is_resized(&self, addr: u64) -> bool {
        self.resized.contains(&addr)
    }

    /// The address in the file of the compressed block that the one at `addr`
    /// is the first part of.
    pub(crate) fn whole_block(&self, addr: u64) -> Option<u64> {
        self.shortened.get(&addr).copied()
    }
}

/// The bytes of a file, with those that a [`Correction`] adds.
#[derive(Clone, Copy)]
pub(crate) struct FileView<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) correction: Option<&'a Correction>,
}

impl<'a> From<&'a [u8]> for FileView<'a> {
    fn from(data: &'a [u8]) -> Self {
        FileView { data, correction: None }
    }
}

impl<'a> FileView<'a> {
    /// The bytes that hold `addr`, and its position in them.
    pub(crate) fn part(&self, addr: u64) -> (&'a [u8], u64) {
        match self.correction {
            Some(c) if addr >= c.kept && !c.appended.is_empty() => (&c.appended, addr - c.kept),
            _ => (self.data, addr),
        }
    }

    /// Where the file ends, with what is added.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn end(&self) -> u64 {
        let end = |c: &Correction| c.kept + c.appended.len() as u64;
        self.correction.map_or(self.data.len() as u64, end)
    }

    /// See [`bytes_from`](crate::blocks::common::bytes_from).
    pub(crate) fn bytes_from(&self, addr: u64, min: u64) -> Result<&'a [u8], MdfError> {
        let (data, at) = self.part(addr);
        crate::blocks::common::bytes_from(data, at, min)
    }
}

impl ByteRangeReader for FileView<'_> {
    type Error = MdfError;

    fn read_range(&mut self, offset: u64, length: u64) -> Result<Vec<u8>, MdfError> {
        self.read_range_cow(offset, length).map(Cow::into_owned)
    }

    fn read_range_cow(&mut self, offset: u64, length: u64) -> Result<Cow<'_, [u8]>, MdfError> {
        let (data, at) = self.part(offset);
        slice_range(data, at, length).map(Cow::Borrowed)
    }
}
