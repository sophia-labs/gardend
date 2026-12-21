use super::*;

fn member(kind: &str, id: &str, incarnation: Option<&str>) -> Value {
    json!({"sourceKind":kind,"objectId":id,"objectIncarnation":incarnation,
           "localDigest":"d".repeat(64),"sourceVersion":"current","durable":true})
}

fn fixture() -> Value {
    json!({
        "schemaVersion":1,"graphId":"quartos","graphIncarnation":"G:1","revision":5,
        "complete":true, "epoch":"7",
        "manifest":{"complete":true,"members":[
            member("ydoc","workspace",None),
            member("ydoc","document:x",Some("doc:1")),
            member("ydoc","document:y",Some("doc:2")),
            member("current-state","resource:photo",None),
            member("event-log","document-history:H",None),
            member("current-state","legacy-rdf-baseline",None),
            member("derived","rdf-projection-snapshot",None),
            member("derived","semantic-corpus",None),
            member("event-log","operation:other",None),
        ]},
        "documents":[
            {"documentId":"y","updateBase64":"Y","revision":11},
            {"documentId":"x","updateBase64":"X","revision":22}
        ],
        "resources":[{"resourceId":"photo","dataBase64":"P","filename":"new"}],
        "documentHistory":[{"historyId":"H","meta":{"time":12},"payload":{"v":"old"}}],
        "semanticCorpus":[{"content":"X"}],
        "workspace":{"updateBase64":"W"},
        "legacyBaseline":{"rdfSnapshot":{"data":"original"}},
        "projectionSnapshot":{"data":"current","sourceRevision":5},
        "receipts":[{"id":"new"}], "conflicts":[{"id":"other"}], "conflictsDigest":"separate"
    })
}

fn offer(bundle: &Value, indices: &[usize]) -> Offer {
    let keys: Vec<_> = indices
        .iter()
        .map(|i| key("quartos", "G:1", &bundle["manifest"]["members"][*i]).unwrap())
        .collect();
    Offer::parse(&json!({"knownSourceParts":keys}), "quartos", Some("G:1")).unwrap()
}

#[test]
fn wire_key_binds_both_lifetimes_and_handles_unicode() {
    let m = member("ydoc", "document:早期 \"part\"\n", Some("doc:1"));
    let id = key("quartos", "G:1", &m).unwrap();
    assert_eq!(
        id,
        "2239671f2e641f09c749e4ea3dad17df2fceffae123b7f57325f9646a0f653fb"
    );
    assert_eq!(
        key("quartos", "G:2", &m).unwrap(),
        "090c3b1a00464354402dd2362d6dd53c9bad9bd7aac52ec586320f88c42a6563"
    );
    assert_ne!(id, key("other", "G:1", &m).unwrap());
    let mut next = m.clone();
    next["objectIncarnation"] = json!("doc:2");
    assert_ne!(id, key("quartos", "G:1", &next).unwrap());
    next = m.clone();
    next["durable"] = json!(false);
    assert!(key("quartos", "G:1", &next).is_none());
}

#[test]
fn reject_bad_offers_before_a_pull() {
    let key = "a".repeat(64);
    let good = json!({"knownSourceParts":[key.clone()]});
    assert!(Offer::parse(&good, "q", None).is_err());
    assert!(Offer::parse(&good, "q", Some("")).is_err());
    assert!(Offer::parse(&good, "q", Some("first")).is_ok());
    let max = (0..LIMIT).map(|i| format!("{i:064x}")).collect::<Vec<_>>();
    assert!(Offer::parse(&json!({"knownSourceParts":max}), "q", Some("first")).is_ok());
    for invalid in [
        json!([]),
        json!(null),
        json!([key.clone(), key]),
        json!([false]),
        json!(["A".repeat(64)]),
        json!(["abc"]),
        json!({}),
        json!((0..=LIMIT).map(|i| format!("{i:064x}")).collect::<Vec<_>>()),
    ] {
        assert!(Offer::parse(&json!({"knownSourceParts":invalid}), "q", Some("first")).is_err());
    }
}

#[test]
fn no_match_no_offer_or_different_lifetime_preserves_the_old_reply() {
    let before = fixture();
    assert_eq!(Offer::default().transfer(before.clone()), before);
    assert_eq!(offer(&before, &[8]).transfer(before.clone()), before);
    let mut new = before.clone();
    new["graphIncarnation"] = json!("G:2");
    assert_eq!(
        offer(&before, &[0, 1, 2, 3, 4, 5, 6, 7]).transfer(new.clone()),
        new
    );
    let mut replaced = before.clone();
    replaced["manifest"]["members"][1]["objectIncarnation"] = json!("doc:9");
    assert_eq!(offer(&before, &[1]).transfer(replaced.clone()), replaced);
    let mut updated = before.clone();
    updated["manifest"]["members"][6]["localDigest"] = json!("f".repeat(64));
    assert_eq!(offer(&before, &[6]).transfer(updated.clone()), updated);
    let mut incomplete = before.clone();
    incomplete["manifest"]["complete"] = json!(false);
    assert_eq!(
        offer(&before, &[0]).transfer(incomplete.clone()),
        incomplete
    );
}

#[test]
fn transfer_removes_only_matched_bodies_and_retains_fresh_ledger_fields() {
    let old = fixture();
    let known = offer(&old, &[2, 3, 4, 1, 5, 0, 7, 6, 8]);
    let mut fresh = old.clone();
    fresh["documents"][0]["updateBase64"] = json!("changed");
    fresh["manifest"]["members"][2]["localDigest"] = json!("a".repeat(64));
    fresh["documents"][1]["revision"] = json!(99);
    fresh["conflicts"][0]["id"] = json!("new");
    fresh["receipts"][0]["id"] = json!("applied");
    let wire = known.transfer(fresh.clone());
    assert!(wire.get("complete").is_none());
    assert_eq!(wire["transfer"], FORMAT);
    assert_eq!(wire["reused"], json!([4, 7, 5, 6, 3, 1, 2]));
    let mut expected = fresh;
    expected["complete"] = json!(false);
    for p in [
        "/legacyBaseline/rdfSnapshot/data",
        "/projectionSnapshot/data",
        "/workspace/updateBase64",
        "/semanticCorpus",
        "/documents/1/updateBase64",
        "/resources/0/dataBase64",
        "/documentHistory/0/payload",
    ] {
        *expected.pointer_mut(p).unwrap() = Value::Null;
    }
    assert_eq!(wire["partial"], expected);
}
