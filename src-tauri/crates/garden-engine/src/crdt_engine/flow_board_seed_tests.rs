//! The flow board seeded from the golden fixture and restored forward (moved from `minimal_edit/ytree_tests.rs`,
//! which lives in garden-docmodel and cannot reach `crate::flow_board`).

use serde_json::Value;
use yrs::updates::decoder::Decode;
use yrs::{Doc, ReadTxn, StateVector, Transact};

use super::minimal_edit::ytree::restore_map_roots;
use super::minimal_edit::OpCounts;

const GOLDEN_BOARD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/flow/golden-board.json"
));

/// Restore `roots` of `current` toward `target` in one transaction; returns the counts.
fn restore(current: &Doc, target: &Doc, roots: &[&str]) -> OpCounts {
    let target_txn = target.transact();
    let mut txn = current.transact_mut();
    restore_map_roots(&mut txn, roots, &target_txn)
}

/// The golden board with one requirement edited and one task dropped, so the two boards differ in a row
/// field and in an `order` array.
fn edited_board_text() -> String {
    let mut board: Value = serde_json::from_str(GOLDEN_BOARD).expect("golden board parses");
    let requirements = board["requirements"].as_array_mut().expect("requirements");
    let row = requirements[0].as_object_mut().expect("row");
    let field = row
        .iter()
        .find(|(key, value)| key.as_str() != "id" && value.is_string())
        .map(|(key, _)| key.clone())
        .expect("a string field to edit");
    let edited = format!("{}-edited", row[&field].as_str().unwrap_or_default());
    row.insert(field, Value::String(edited));
    board["tasks"].as_array_mut().expect("tasks").pop();
    serde_json::to_string(&board).expect("serialize")
}

#[test]
fn flow_board_seed_round_trip() {
    let golden = crate::flow_board::board_from_json(GOLDEN_BOARD).expect("seed golden");
    let edited = crate::flow_board::board_from_json(&edited_board_text()).expect("seed edited");
    let export = |doc: &Doc| crate::flow_board::board_export_json(doc, None).json;
    assert_ne!(
        export(&golden),
        export(&edited),
        "the two boards must differ before the restore"
    );

    // Restore A (the edited board, 'now') toward B (the golden board, the 'snapshot').
    let counts = restore(&edited, &golden, &["resource", "scene"]);
    assert!(!counts.is_zero(), "the boards differ, so something changed");
    assert_eq!(
        export(&edited),
        export(&golden),
        "the exported boards are equal"
    );

    // And back again: now the other direction changes things, and a second restore is a no-op.
    let again = restore(&edited, &golden, &["resource", "scene"]);
    assert!(
        again.is_zero(),
        "restoring twice is the same as once: {again:?}"
    );

    // A round trip through bytes: the restored board survives an encode/decode.
    let bytes = edited
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    let reloaded = Doc::new();
    reloaded
        .transact_mut()
        .apply_update(yrs::Update::decode_v1(&bytes).expect("decode"))
        .expect("apply");
    assert_eq!(export(&reloaded), export(&golden));
}
