//! Packs: many small files in one object, so a checkpoint costs a few PUTs
//! however many small files changed (cloud-4 `design/storage.md` section 2.3;
//! R2 bills each PUT as a Class A operation).
//!
//! A pack is the members' stored bytes, concatenated. Each member is encoded
//! on its own (zstd or raw), so one member can later be read by a range GET
//! without the rest. The manifest is the pack's only index; a pack holds
//! members of one class, so a hot repack never needs a cold byte.

use std::collections::BTreeMap;

use super::chunk::{decode_object, encode_object};
use super::manifest::{hash_hex, Encoding, FileClass, Location, Manifest, PackSlice};

/// Builds one pack in memory.
pub struct PackBuilder {
    bytes: Vec<u8>,
    /// (member's caller index, offset, stored size, encoding)
    members: Vec<(usize, u64, u64, Encoding)>,
}

/// A finished pack: its bytes, its name, and where each member landed.
pub struct BuiltPack {
    pub bytes: Vec<u8>,
    pub b3: String,
    /// (member's caller index, its slice)
    pub slices: Vec<(usize, PackSlice)>,
}

impl PackBuilder {
    pub fn with_capacity(capacity: u64) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity.min(usize::MAX as u64) as usize),
            members: Vec::new(),
        }
    }

    /// Encode `raw` (when `compress` and it pays) and append it.
    pub fn push_raw(&mut self, index: usize, raw: &[u8], compress: bool) -> Result<(), String> {
        let (stored, encoding) = encode_object(raw, compress)?;
        self.push_stored(index, &stored, encoding);
        Ok(())
    }

    /// Append bytes that are already encoded (a repack moves members as
    /// they are stored).
    pub fn push_stored(&mut self, index: usize, stored: &[u8], encoding: Encoding) {
        let offset = self.bytes.len() as u64;
        self.bytes.extend_from_slice(stored);
        self.members
            .push((index, offset, stored.len() as u64, encoding));
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    pub fn finish(self) -> BuiltPack {
        let b3 = hash_hex(&self.bytes);
        let slices = self
            .members
            .into_iter()
            .map(|(index, offset, size, encoding)| {
                (
                    index,
                    PackSlice {
                        pack: b3.clone(),
                        offset,
                        size,
                        encoding,
                    },
                )
            })
            .collect();
        BuiltPack {
            bytes: self.bytes,
            b3,
            slices,
        }
    }
}

/// Group members (already in their final order) into packs: consecutive
/// members of one class, each pack's raw total at most `target` (a member
/// larger than `target` gets a pack of its own). Members are given as (class,
/// raw size); the answer is lists of member indexes.
pub fn plan_packs(members: &[(FileClass, u64)], target: u64) -> Vec<Vec<usize>> {
    let mut packs: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut current_class: Option<FileClass> = None;
    let mut current_bytes: u64 = 0;
    for (index, (class, size)) in members.iter().enumerate() {
        let fits = current_bytes.saturating_add(*size) <= target;
        if !current.is_empty() && (current_class != Some(*class) || !fits) {
            packs.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current.push(index);
        current_class = Some(*class);
        current_bytes = current_bytes.saturating_add(*size);
    }
    if !current.is_empty() {
        packs.push(current);
    }
    packs
}

/// Read one member out of a whole pack's bytes and verify it against the
/// file it is: its stored range must lie in the pack, and its decoded bytes
/// must have the file's size and hash.
pub fn read_member<'p>(
    pack: &'p [u8],
    slice: &PackSlice,
    path: &str,
    size: u64,
    b3: &str,
) -> Result<std::borrow::Cow<'p, [u8]>, String> {
    read_member_at(pack, 0, slice, path, size, b3)
}

/// Decode a member from a verified pack or a returned range. Address
/// it relative to the actual bytes in hand. The decoded member always
/// needs its own verification, including on a shared range read.
pub(super) fn read_member_at<'p>(
    pack: &'p [u8],
    base: u64,
    slice: &PackSlice,
    path: &str,
    size: u64,
    b3: &str,
) -> Result<std::borrow::Cow<'p, [u8]>, String> {
    let start = slice
        .offset
        .checked_sub(base)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| format!("{path}: slice offset outside returned bytes"))?;
    let len = usize::try_from(slice.size).map_err(|_| format!("{path}: slice size overflows"))?;
    let stored = start
        .checked_add(len)
        .and_then(|end| pack.get(start..end))
        .ok_or_else(|| format!("{path}: its slice lies outside pack {}", slice.pack))?;
    read_stored_member(stored, slice, path, size, b3)
}

/// Decode one member's stored bytes (a range GET of exactly its slice, or the
/// slice cut out of a whole pack) and verify them against the file it is:
/// its decoded bytes must have the file's size and hash. A range GET is
/// verified by the member's own hash, so the cold seam fetches one member
/// without the rest of its pack.
pub fn read_stored_member<'p>(
    stored: &'p [u8],
    slice: &PackSlice,
    path: &str,
    size: u64,
    b3: &str,
) -> Result<std::borrow::Cow<'p, [u8]>, String> {
    if stored.len() as u64 != slice.size {
        return Err(format!(
            "{path}: {} stored bytes from pack {}, expected {}",
            stored.len(),
            slice.pack,
            slice.size
        ));
    }
    let raw = decode_object(stored, slice.encoding, size)
        .map_err(|error| format!("{path} in pack {}: {error}", slice.pack))?;
    if raw.len() as u64 != size || hash_hex(&raw) != b3 {
        return Err(format!(
            "{path}: the bytes in pack {} do not match the manifest (corrupt or altered object)",
            slice.pack
        ));
    }
    Ok(raw)
}

/// When a repack is due (design section 2.3, "Repacking").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepackPolicy {
    /// A pack whose live bytes are under this many thousandths of its size is
    /// rewritten (design: half).
    pub min_live_permille: u64,
    /// More packs than this in one class rewrites every pack of that class.
    pub max_packs: usize,
}

impl Default for RepackPolicy {
    fn default() -> Self {
        Self {
            min_live_permille: 500,
            max_packs: 64,
        }
    }
}

/// The packs a repack would rewrite, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepackPlan {
    /// Pack hashes to rewrite, ascending.
    pub packs: Vec<String>,
    /// Live bytes those packs still hold (what the rewrite moves).
    pub live_bytes: u64,
    /// Dead bytes the rewrite frees once garbage collection runs.
    pub dead_bytes: u64,
}

impl RepackPlan {
    pub fn is_empty(&self) -> bool {
        self.packs.is_empty()
    }
}

/// Live bytes per pack the manifest's files reference.
pub fn live_bytes_by_pack(manifest: &Manifest) -> BTreeMap<&str, u64> {
    let mut live: BTreeMap<&str, u64> = BTreeMap::new();
    for entry in &manifest.files {
        if let Location::Pack(slice) = &entry.loc {
            *live.entry(slice.pack.as_str()).or_default() += slice.size;
        }
    }
    live
}

pub fn plan_repack(manifest: &Manifest, policy: &RepackPolicy) -> RepackPlan {
    let live = live_bytes_by_pack(manifest);
    let mut chosen: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for class in [FileClass::Hot, FileClass::Cold] {
        let packs: Vec<_> = manifest
            .packs
            .iter()
            .filter(|pack| pack.class == class)
            .collect();
        let consolidate = packs.len() > policy.max_packs;
        for pack in packs {
            let live_bytes = live.get(pack.b3.as_str()).copied().unwrap_or(0);
            let sparse = live_bytes.saturating_mul(1000)
                < pack.size.saturating_mul(policy.min_live_permille);
            if consolidate || sparse {
                chosen.insert(
                    pack.b3.as_str(),
                    (live_bytes, pack.size - live_bytes.min(pack.size)),
                );
            }
        }
    }
    RepackPlan {
        packs: chosen.keys().map(|b3| b3.to_string()).collect(),
        live_bytes: chosen.values().map(|(live, _)| live).sum(),
        dead_bytes: chosen.values().map(|(_, dead)| dead).sum(),
    }
}
