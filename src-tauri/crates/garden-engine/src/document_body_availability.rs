//! Imported absence is not an empty document and must never enter ghost healing.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

pub const RELATIVE_PATH: &str = ".migration/preservation-v2/unavailable-bodies.json";

pub fn unavailable_documents(graph_dir: &Path) -> Result<Vec<Value>, String> {
    let path = graph_dir.join(RELATIVE_PATH);
    // Hot on an object cell (`object::layout::file_class`): read on every document read and every
    // SPARQL fence. A checkpoint written before it was reclassified records it cold; the hydrate
    // writes it anyway (`layout::left_remote`), and the seam is the last guard.
    crate::durable_plane::cold::ensure_resident(&path)?;
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let claim_path = graph_dir.join(".migration/preservation-v2/claim.json");
            if claim_path.exists() {
                let claim: Value = crate::storage::read_json(&claim_path)?;
                if claim.get("unavailableBodiesSha256").is_some() {
                    return Err("source body availability marker missing".into());
                }
            }
            return Ok(Vec::new());
        }
        Err(e) => return Err(e.to_string()),
        Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
            return Err("invalid source body availability file".into())
        }
        Ok(_) => {}
    }
    let index: Value = crate::storage::read_json(&path)?;
    let claim: Value =
        crate::storage::read_json(&graph_dir.join(".migration/preservation-v2/claim.json"))?;
    if index["schemaVersion"] != 1
        || index["state"] != "source-body-unavailable"
        || [
            "operationId",
            "archiveSha256",
            "sourceUserId",
            "sourceGraphId",
            "targetGraphIncarnation",
            "targetGeneration",
        ]
        .iter()
        .any(|key| index[*key].is_null() || index[*key] != claim[*key])
        || index["sourceGraphId"].as_str() != graph_dir.file_name().and_then(|n| n.to_str())
    {
        return Err("source body availability claim mismatch".into());
    }
    let rows = index["documents"]
        .as_array()
        .ok_or("invalid unavailable document inventory")?;
    let rows_hash = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(rows).map_err(|e| e.to_string())?)
    );
    if claim["unavailableBodiesSha256"] != rows_hash {
        return Err("source body availability inventory hash mismatch".into());
    }
    let mut ids = std::collections::BTreeSet::new();
    for row in rows {
        let id = row["documentId"]
            .as_str()
            .ok_or("missing unavailable document ID")?;
        crate::ids::validate_local_id(id, "unavailable document ID")?;
        if !ids.insert(id)
            || row["reason"] != "absent-current-saved-object"
            || row["sourceUserId"] != claim["sourceUserId"]
            || row["sourceGraphId"] != claim["sourceGraphId"]
            || !row["inventorySha256"].as_str().is_some_and(|hash| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            || row["metadata"].as_object().is_none()
        {
            return Err("invalid unavailable document identity/metadata".into());
        }
    }
    Ok(rows.clone())
}

pub fn require_available(graph_dir: &Path, document_id: &str) -> Result<(), String> {
    if unavailable_documents(graph_dir)?
        .iter()
        .any(|row| row["documentId"] == document_id)
    {
        return Err(format!(
            "source_body_unavailable: {document_id}; retained source metadata is not an empty body"
        ));
    }
    Ok(())
}

pub fn require_state_path_available(path: &Path) -> Result<(), String> {
    if let Some((graph_dir, id)) =
        crate::document_tombstone_store::document_identity_from_ydoc_state_path(path)?
    {
        require_available(&graph_dir, &id)?;
    }
    Ok(())
}
