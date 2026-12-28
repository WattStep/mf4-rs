//! Saving, loading and checking an index.

use super::{MdfIndex, UnsortedGroup, check_block_sizes};
use crate::error::MdfError;
#[cfg(not(target_arch = "wasm32"))]
use crate::output_file::replace_file;

impl MdfIndex {
    /// Save the index to a JSON file.
    ///
    /// Not available on `wasm32-unknown-unknown`; use [`to_json`](Self::to_json) instead.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn save(&self, index_path: &str) -> Result<(), MdfError> {
        let json = self.to_json()?;
        // An index that is there is kept when this fails.
        replace_file(std::path::Path::new(index_path), &[], |mut file| {
            Ok(std::io::Write::write_all(&mut file, json.as_bytes())?)
        })
    }

    /// Load an index from a JSON file.
    ///
    /// Not available on `wasm32-unknown-unknown`; use [`from_json`](Self::from_json) instead.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load(index_path: &str) -> Result<Self, MdfError> {
        let json = std::fs::read_to_string(index_path).map_err(|e| MdfError::at_path(e, "open", index_path))?;
        Self::from_json(&json)
    }

    /// Serialize the index to a JSON string (available on all targets).
    pub fn to_json(&self) -> Result<String, MdfError> {
        serde_json::to_string_pretty(self).map_err(MdfError::Json)
    }

    /// Deserialize an index from a JSON string (available on all targets).
    ///
    /// The deserialized index is [validated](Self::validate) so hostile or
    /// stale index data errors here instead of panicking later during reads.
    pub fn from_json(json: &str) -> Result<Self, MdfError> {
        let mut index: Self = serde_json::from_str(json).map_err(MdfError::Json)?;
        index.link_unsorted()?;
        index.validate()?;
        Ok(index)
    }

    /// Give each group in an unsorted data group its data.
    fn link_unsorted(&mut self) -> Result<(), MdfError> {
        for group in &mut self.channel_groups {
            if let Some(UnsortedGroup { data, .. }) = group.unsorted {
                let data = self.unsorted.get(data).ok_or_else(|| {
                    MdfError::InvalidIndex(format!(
                        "a channel group refers to unsorted data group {data}, which is missing"
                    ))
                })?;
                group.unsorted_data = Some(data.clone());
            }
        }
        Ok(())
    }

    /// Validate structural invariants of the index.
    ///
    /// Called from [`Self::from_json`] / [`Self::load`] so that
    /// malformed (hostile or stale) index data returns an error instead of
    /// causing panics, integer underflow, or huge allocations during reads.
    pub fn validate(&self) -> Result<(), MdfError> {
        for data in &self.unsorted {
            check_block_sizes(data.blocks.iter(), self.file_size)?;
            let mut total = 0u64;
            for block in &data.blocks {
                if block.file_offset.checked_add(block.size).is_none() {
                    return Err(MdfError::InvalidIndex("data block offset overflows".to_string()));
                }
                total = total.saturating_add(Self::data_section_size(block)?);
            }
            data.places.validate(total)?;
        }
        for group in &self.channel_groups {
            let group_name = group.name.as_deref().unwrap_or("<unnamed>");
            for db in group.data_blocks.iter().chain(&group.invalidation_blocks) {
                if db.size < 24 {
                    return Err(MdfError::InvalidIndex(format!(
                        "group '{}' data block at offset {} has size {} \
                         (smaller than the 24-byte block header)",
                        group_name, db.file_offset, db.size
                    )));
                }
                if db.file_offset.checked_add(db.size).is_none() {
                    return Err(MdfError::InvalidIndex(format!(
                        "group '{}' data block at offset {} with size {} \
                         overflows the file address space",
                        group_name, db.file_offset, db.size
                    )));
                }
            }
            if !group.data_blocks.is_empty() {
                Self::checked_record_size(group)
                    .map_err(|_| MdfError::InvalidIndex("a channel group has data but record size 0".into()))?;
            }
            group.check_list_data()?;
            if let Some((data, position)) = group.mixed()? {
                let own = data.places.group(position)?;
                let texts = group.channels.iter().filter_map(|c| c.text_group);
                let size = u64::from(group.record_size) + u64::from(group.invalidation_bytes);
                let sound = !own.text
                    && own.size == size
                    && data.places.id_len() == group.record_id_len
                    && !group.list_data
                    && texts.map(|t| data.places.group(t)).all(|t| t.is_ok_and(|t| t.text));
                if !sound {
                    return Err(MdfError::InvalidIndex(format!(
                        "the records of group '{group_name}' do not fit its unsorted data group"
                    )));
                }
            }
            check_block_sizes(
                group.data_blocks.iter().chain(&group.invalidation_blocks),
                self.file_size,
            )?;
            let sources = self.sources.len();
            for (owner, source) in std::iter::once(("the group", group.source))
                .chain(group.channels.iter().map(|c| ("a channel", c.source)))
            {
                if source.is_some_and(|i| i >= sources) {
                    return Err(MdfError::InvalidIndex(format!(
                        "{owner} of group '{group_name}' refers to source {} \
                         but the index has {sources}",
                        source.unwrap_or_default()
                    )));
                }
            }
            for channel in &group.channels {
                check_block_sizes(channel.vlsd_data_blocks.iter(), self.file_size)?;
                for db in &channel.vlsd_data_blocks {
                    if db.size < 24 {
                        return Err(MdfError::InvalidIndex(format!(
                            "group '{}' VLSD data block at offset {} has size {} \
                             (smaller than the 24-byte block header)",
                            group_name, db.file_offset, db.size
                        )));
                    }
                    if db.file_offset.checked_add(db.size).is_none() {
                        return Err(MdfError::InvalidIndex(format!(
                            "group '{}' VLSD data block at offset {} with size {} \
                             overflows the file address space",
                            group_name, db.file_offset, db.size
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}
