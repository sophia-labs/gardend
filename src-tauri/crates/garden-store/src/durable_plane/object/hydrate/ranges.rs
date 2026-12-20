//! Many small files can point into the same old pack. Fetch adjacent
//! stored slices together, never across a hole. Independent ranges share
//! the same worker and byte budgets as complete packs.
//!
//! The only input to a range is a selected, validated member of this
//! pack. Class selection, hashes, file identities and readiness still
//! belong to the existing hydrate. See proofs/rdf/PackRanges.lean.

use super::super::layout::MIB;
use super::{ByteRange, FileEntry, Location, PackRecord};

pub(super) struct Group<'m> {
    pub(super) range: ByteRange,
    pub(super) members: Vec<&'m FileEntry>,
}

/// One transfer for a run of neighbours up to 1 MiB. An individual
/// member is always fetched whole, including in a nonstandard layout.
pub(super) fn group<'m>(
    record: &PackRecord,
    members: Vec<&'m FileEntry>,
) -> Result<Vec<Group<'m>>, String> {
    let mut intervals = Vec::with_capacity(members.len());
    for file in members {
        let Location::Pack(slice) = &file.loc else {
            return Err(format!("{}: not a pack member", file.path));
        };
        let end = slice
            .offset
            .checked_add(slice.size)
            .filter(|&end| slice.size > 0 && end <= record.size && slice.pack == record.b3)
            .ok_or_else(|| format!("{}: invalid slice in pack {}", file.path, record.b3))?;
        intervals.push((slice.offset, end, file));
    }
    intervals.sort_unstable_by_key(|&(start, end, entry)| (start, end, &entry.path));
    let mut groups: Vec<Group<'m>> = Vec::new();
    for (start, end, file) in intervals {
        if let Some(last) = groups.last_mut() {
            let left = last.range.offset;
            let right = left + last.range.len;
            // The inputs are sorted by start. A repeated reference to
            // the same bytes still materializes a separate verified file.
            if start <= right && (end <= right || end - left <= MIB) {
                last.range.len = right.max(end) - left;
                last.members.push(file);
                continue;
            }
        }
        groups.push(Group {
            range: ByteRange {
                offset: start,
                len: end - start,
            },
            members: vec![file],
        });
    }
    Ok(groups)
}

#[cfg(test)]
mod tests;
