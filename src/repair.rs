//! Finishing the file of a recording that crashed or was never finalized.
//!
//! [`plan`] says what to change. The output is a copy of the input, new block
//! lists at its end, the changed links, lengths and counts, and the
//! `MDF     ` mark as the very last step.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

use crate::error::MdfError;
use crate::output_file::replace_file;
use crate::parsing::unfinished::{Outcome, plan};
use crate::types::RepairReport;

/// Finish the file of a recording that crashed or was never finalized.
///
/// Lists every whole record that is in the file, also those written after the
/// last flush, corrects block lengths and record counts, and marks the file as
/// finished. A finished, intact file is copied unchanged.
///
/// What is not recovered:
///
/// * an incomplete record or block at the end, and zeros there (they come from
///   preallocated files and power cuts);
/// * the last records of a group when the text they refer to is not in the file.
///   When none of a channel's text is, the channel is marked as invalid
///   instead, and the other channels keep all records;
/// * data blocks that no list names, when several groups could own them. Only
///   their length tells: groups with records of different sizes can lose blocks
///   as well, as 48 bytes are three records of 16 bytes or two of 24. Flush soon
///   after the start of a recording and regularly from then on.
///
/// Files of other programs are repaired if they are sorted and only their
/// record counts, the length of the last data block or the end of the block
/// list are missing.
///
/// The output is written to a temporary file in its directory, forced onto the
/// physical disk, and renamed when it is complete, so `output_path` may be the input itself, and a failed
/// repair leaves an existing output file as it was. No program may still be
/// writing to the input.
///
/// # Arguments
/// * `input_path` - Path to the damaged MF4 file
/// * `output_path` - Destination path for the repaired file
///
/// # Errors
/// [`MdfError::Unsupported`] for a file that is unfinished in another way or
/// unsorted, and other errors for one whose metadata is damaged or cut off.
pub fn repair_file(input_path: &str, output_path: &str) -> Result<RepairReport, MdfError> {
    replace_file(output_path.as_ref(), &[input_path.as_ref()], |output| {
        repair_to_file(input_path, output)
    })
}

fn repair_to_file(input_path: &str, mut output: File) -> Result<RepairReport, MdfError> {
    let failed = |e| MdfError::at_path(e, "open", input_path);
    let mut input = File::open(input_path).map_err(failed)?;
    let (plan, size) = {
        let mapped = crate::mapping::map(&input).map_err(failed)?;
        let plan = plan(&mapped).map_err(|e| e.in_file(input_path))?;
        if plan.changes.as_ref().is_some_and(|c| !c.places.is_empty()) {
            return Err(MdfError::Unsupported(format!(
                "cannot repair an unsorted file (several channel groups share one data group): '{input_path}'"
            )));
        }
        (plan, mapped.len() as u64)
    };
    let Outcome { report, changes } = plan;
    let copied = changes.as_ref().map_or(size, |c| c.kept);
    input.seek(SeekFrom::Start(0))?;
    if std::io::copy(&mut input.take(copied), &mut output)? != copied {
        return Err(MdfError::InvalidFile(format!(
            "'{input_path}' became shorter during the repair"
        )));
    }
    if let Some(changes) = changes {
        output.write_all(&changes.appended)?;
        for (position, bytes) in &changes.patches {
            output.seek(SeekFrom::Start(*position))?;
            output.write_all(bytes)?;
        }
        // id_unfin_flags and id_custom_unfin_flags, and then the mark.
        output.seek(SeekFrom::Start(60))?;
        output.write_all(&[0; 4])?;
        output.seek(SeekFrom::Start(0))?;
        output.write_all(b"MDF     ")?;
    }
    output.flush()?;
    // The output may replace the only copy of the recording. A device cannot
    // always be synced.
    if output.metadata()?.is_file() {
        output.sync_all()?;
    }
    Ok(report)
}
