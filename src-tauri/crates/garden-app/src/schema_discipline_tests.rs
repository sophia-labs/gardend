//! Schema discipline (E1 of the humanities revision,
//! plans/2026-12-08-tragoedie-trauerspiel/ENGINE-FINDINGS.md findings 1-4 and
//! 11), end to end through the real MCP dispatch table against a disposable
//! graph, as `typed_objects_tests` drives the typed-object tools. The drama
//! graph's own ontology proposals are the fixtures: v1 held fields keyed
//! `kind` and `subject` that `propose_domain_ontology` accepted and no record
//! could ever carry. No mocks.
use crate::mcp_dispatch_registry::McpCallCtx;
use crate::workflow_plan_tests::{call, ok, with_graph, GRAPH};
use serde_json::{json, Value};

const DRAMA_V1: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/emporium/drama/v1-proposal.json"
));
const DRAMA_V3: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/emporium/drama/v3-proposal.json"
));
const DRAMA_V4: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/emporium/drama/v4-proposal.json"
));
const DRAMA_V5: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/emporium/drama/v5-example.json"
));
const CATALOG: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../garden-engine/src/mcp_tool_catalog.json"
));

fn fixture(text: &str) -> Value {
    serde_json::from_str(text).expect("the fixture is JSON")
}

fn propose(ctx: &McpCallCtx<'_>, args: Value) -> Result<Value, String> {
    call(ctx, "propose_domain_ontology", args)
}

fn write(ctx: &McpCallCtx<'_>, records: Value, dry_run: bool) -> Result<Value, String> {
    call(
        ctx,
        "emporium_write",
        json!({ "vocab": "workspace", "records": records, "dry_run": dry_run }),
    )
}

fn written(ctx: &McpCallCtx<'_>, records: Value) -> Vec<String> {
    let out = write(ctx, records.clone(), false)
        .unwrap_or_else(|error| panic!("emporium_write {records}: {error}"));
    assert_eq!(out["ok"], true, "{out}");
    out["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| r["subject"].as_str().expect("subject").to_string())
        .collect()
}

/// The same refusal on a dry run and on a real write (nothing written).
fn refused_both_ways(ctx: &McpCallCtx<'_>, records: Value) -> String {
    let preview = write(ctx, records.clone(), true)
        .err()
        .unwrap_or_else(|| panic!("a dry run accepted {records}"));
    let real = write(ctx, records.clone(), false)
        .err()
        .unwrap_or_else(|| panic!("a real write accepted {records}"));
    assert_eq!(preview, real, "a dry run and a real write disagree");
    preview
}

fn catalog_entry<'a>(result: &'a Value, class: &str) -> &'a Value {
    result["classCatalog"]
        .as_array()
        .expect("classCatalog")
        .iter()
        .find(|entry| entry["name"] == class)
        .unwrap_or_else(|| panic!("no {class} in {result}"))
}

fn field<'a>(entry: &'a Value, key: &str) -> &'a Value {
    entry["fields"]
        .as_array()
        .expect("fields")
        .iter()
        .find(|f| f["key"] == key)
        .unwrap_or_else(|| panic!("no field {key} in {entry}"))
}

/// The list a refusal ends with, after `marker` (`"a, b, c"`).
fn listed_after<'a>(text: &'a str, marker: &str) -> Vec<&'a str> {
    let start = text
        .find(marker)
        .unwrap_or_else(|| panic!("no {marker:?} in {text}"))
        + marker.len();
    text[start..]
        .split(|c: char| c == '.' || c == '\n' || c == '(')
        .next()
        .unwrap_or_default()
        .split(',')
        .map(|item| item.trim().trim_matches('"'))
        .filter(|item| !item.is_empty())
        .collect()
}

// ── item 1: reserved keys ───────────────────────────────────────────────────

#[test]
fn a_field_keyed_with_a_reserved_record_key_is_refused_at_proposal() {
    with_graph(|ctx| {
        // Drama v1 exactly as it was proposed on 12-08 (finding 1: accepted).
        let refusal = propose(ctx, fixture(DRAMA_V1))
            .err()
            .expect("drama v1 has fields keyed kind and subject");
        for offender in [
            "class Work field \"kind\"",
            "class Concept field \"kind\"",
            "class Figure field \"kind\"",
            "class Statement field \"kind\"",
            "class Opposition field \"kind\"",
            "class Reading field \"subject\"",
        ] {
            assert!(
                refusal.contains(offender),
                "{offender} not named: {refusal}"
            );
        }
        assert!(
            refusal.contains(
                "Reserved keys: kind, localId, clientRef, client_ref, subject, vocab, \
                 supersedes, supersedesRef, supersedes_ref, contradicts, contradictsRef, \
                 contradicts_ref"
            ),
            "{refusal}"
        );
        // Nothing was stored: the next proposal is version 1.
        let v4 = ok(ctx, "propose_domain_ontology", fixture(DRAMA_V4));
        assert_eq!(v4["ontologyVersion"], "1", "{v4}");

        // Every key the lane reserves, one at a time.
        for key in listed_after(&refusal, "Reserved keys: ") {
            let refusal = propose(
                ctx,
                json!({ "classes": [{ "name": "Probe", "fields": [
                    { "key": "title", "datatype": "string" },
                    { "key": key, "datatype": "string" }
                ]}]}),
            )
            .err()
            .unwrap_or_else(|| panic!("a field keyed {key} was accepted"));
            assert!(
                refusal.contains(&format!("class Probe field {key:?}")),
                "{refusal}"
            );
        }
    });
}

#[test]
fn drama_v4_and_v3_are_accepted_unchanged() {
    with_graph(|ctx| {
        let v3 = ok(ctx, "propose_domain_ontology", fixture(DRAMA_V3));
        assert_eq!(v3["status"], "ok", "{v3}");
        let v4 = ok(ctx, "propose_domain_ontology", fixture(DRAMA_V4));
        assert_eq!(v4["status"], "ok", "{v4}");
        assert_eq!(v4["ontologyVersion"], "2", "{v4}");
        let reading = catalog_entry(&v4, "Reading");
        let mut keys: Vec<&str> = reading["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["key"].as_str().unwrap())
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "basis",
                "basisRef",
                "claim",
                "concerns",
                "confidence",
                "evidence",
                "relatesTo",
                "relation",
                "witness"
            ]
        );
        assert!(field(reading, "concerns").get("to").is_none());
        // v3's classes are kept.
        catalog_entry(&v4, "Work");
    });
}

// ── item 2: controlled values ───────────────────────────────────────────────

fn mention_with_modes() -> Value {
    json!({ "classes": [{
        "name": "Mention",
        "fields": [
            { "key": "surface", "datatype": "string", "required": true },
            { "key": "mode", "datatype": "string", "required": true,
              "oneOf": ["names", "quotes", "paraphrases", "alludes", "unnamed"] },
            { "key": "function", "datatype": "string", "multi": true,
              "oneOf": ["authority", "evidence", "example", "foil"] }
        ]
    }]})
}

#[test]
fn a_value_outside_one_of_is_refused_the_same_on_a_dry_run_and_a_write() {
    with_graph(|ctx| {
        let proposed = ok(ctx, "propose_domain_ontology", mention_with_modes());
        let mention = catalog_entry(&proposed, "Mention");
        assert_eq!(
            field(mention, "mode")["oneOf"],
            json!(["names", "quotes", "paraphrases", "alludes", "unnamed"])
        );
        assert_eq!(
            mention["jsonSchema"]["properties"]["mode"]["enum"],
            json!(["names", "quotes", "paraphrases", "alludes", "unnamed"]),
            "{mention}"
        );

        let refusal = refused_both_ways(
            ctx,
            json!([
                { "kind": "Mention", "localId": "m1", "surface": "Sophokles", "mode": "nams" },
                { "kind": "Mention", "localId": "m2", "surface": "Ödipus", "mode": "names",
                  "function": ["evidence", "proof"] }
            ]),
        );
        assert!(
            refusal.contains(
                "records[0] (Mention m1): mode \"nams\" is not one of its allowed values: names, \
                 quotes, paraphrases, alludes, unnamed (did you mean \"names\"?)"
            ),
            "{refusal}"
        );
        assert!(
            refusal.contains(
                "records[1] (Mention m2): function \"proof\" is not one of its allowed values: \
                 authority, evidence, example, foil"
            ),
            "{refusal}"
        );
        assert!(refusal.contains("nothing written"), "{refusal}");

        // Allowed values are written (and pass the derived shape's sh:in).
        let subjects = written(
            ctx,
            json!([{ "kind": "Mention", "localId": "m1", "surface": "Sophokles",
                     "mode": "names", "function": ["authority", "foil"] }]),
        );
        assert_eq!(subjects.len(), 1);

        // oneOf belongs to text fields only.
        let refusal = propose(
            ctx,
            json!({ "classes": [{ "name": "Probe", "fields": [
                { "key": "year", "datatype": "integer", "oneOf": ["1872"] }
            ]}]}),
        )
        .err()
        .expect("oneOf on an integer field");
        assert!(
            refusal.contains("Probe.year has oneOf but its datatype is integer"),
            "{refusal}"
        );
    });
}

// ── item 3: typed links ─────────────────────────────────────────────────────

fn citations() -> Value {
    json!({ "classes": [
        { "name": "Person", "fields": [{ "key": "name", "datatype": "string", "required": true }] },
        { "name": "Work", "fields": [{ "key": "title", "datatype": "string", "required": true }] },
        { "name": "Passage", "fields": [{ "key": "quote", "datatype": "string", "required": true }] },
        { "name": "Citation", "fields": [
            { "key": "inPassage", "datatype": "link", "to": ["Passage"], "required": true },
            { "key": "citedWork", "datatype": "link", "to": "Work", "required": true },
            { "key": "via", "datatype": "uri" }
        ]},
        { "name": "Reading", "fields": [
            { "key": "claim", "datatype": "string", "required": true },
            { "key": "concerns", "datatype": "link", "to": "any", "multi": true, "required": true }
        ]}
    ]})
}

#[test]
fn a_link_must_name_a_live_typed_object_of_an_allowed_class() {
    with_graph(|ctx| {
        let proposed = ok(ctx, "propose_domain_ontology", citations());
        let citation = catalog_entry(&proposed, "Citation");
        assert_eq!(field(citation, "inPassage")["datatype"], "link");
        assert_eq!(
            field(citation, "citedWork")["to"],
            json!([catalog_entry(&proposed, "Work")["iri"]])
        );
        assert_eq!(
            field(catalog_entry(&proposed, "Reading"), "concerns")["to"],
            "any"
        );

        let made = written(
            ctx,
            json!([
                { "kind": "Person", "localId": "nietzsche", "name": "Friedrich Nietzsche" },
                { "kind": "Work", "localId": "gt", "title": "Die Geburt der Tragödie" },
                { "kind": "Passage", "localId": "gt-1", "quote": "Wir werden viel für die ästhetische Wissenschaft gewonnen haben" }
            ]),
        );
        let (person, work, passage) = (&made[0], &made[1], &made[2]);

        // Finding 2, exactly: inPassage urn:x:nope, citedWork a Person.
        let refusal = refused_both_ways(
            ctx,
            json!([{ "kind": "Citation", "localId": "c1",
                     "inPassage": "urn:x:nope", "citedWork": person }]),
        );
        assert!(
            refusal.contains(&format!(
                "records[0] (Citation c1): inPassage <urn:x:nope> names nothing in graph '{GRAPH}' \
                 (no typed object has that IRI, in the graph or in this batch); inPassage links to \
                 a Passage: write the target first, or in the same batch"
            )),
            "{refusal}"
        );
        assert!(
            refusal.contains(&format!(
                "records[0] (Citation c1): citedWork <{person}> is a Person, not a Work"
            )),
            "{refusal}"
        );
        assert!(refusal.contains("2 link value(s)"), "{refusal}");

        // The right targets are accepted; `uri` stays unchecked.
        written(
            ctx,
            json!([{ "kind": "Citation", "localId": "c1", "inPassage": passage,
                     "citedWork": work, "via": "urn:x:nope" }]),
        );

        // A target written in the same batch, before or after the link.
        let batch = written(
            ctx,
            json!([
                { "kind": "Citation", "localId": "c2",
                  "inPassage": format!("{}-2", passage), "citedWork": work },
                { "kind": "Passage", "localId": "gt-1-2", "quote": "die Duplicität des Apollinischen und des Dionysischen" }
            ]),
        );
        assert_eq!(
            batch[1],
            format!("{passage}-2"),
            "the test names the minted IRI"
        );

        // "any": any typed object of this graph, but something.
        written(
            ctx,
            json!([{ "kind": "Reading", "localId": "r1", "claim": "x",
                     "concerns": [person, passage] }]),
        );
        let refusal = refused_both_ways(
            ctx,
            json!([{ "kind": "Reading", "localId": "r2", "claim": "x",
                     "concerns": [work, "https://example.test/elsewhere"] }]),
        );
        assert!(
            refusal.contains("concerns <https://example.test/elsewhere> names nothing"),
            "{refusal}"
        );
        assert!(!refusal.contains(work.as_str()), "{refusal}");

        // A retracted target is not a live one.
        ok(
            ctx,
            "emporium_retract",
            json!({ "subject": work, "rationale": "a test retraction" }),
        );
        let refusal = refused_both_ways(
            ctx,
            json!([{ "kind": "Citation", "localId": "c3", "inPassage": passage,
                     "citedWork": work }]),
        );
        assert!(
            refusal.contains(&format!("citedWork <{work}> is a Work that was retracted")),
            "{refusal}"
        );

        // The definition is checked too.
        for (fields, expected) in [
            (
                json!([{ "key": "about", "datatype": "link" }]),
                "Probe.about is a link but says nothing about its target",
            ),
            (
                json!([{ "key": "about", "datatype": "link", "to": ["Wrok"] }]),
                "Probe.about links to Wrok, which is not a class of vocabulary workspace (did you mean \"Work\"?)",
            ),
            (
                json!([{ "key": "about", "datatype": "uri", "to": ["Work"] }]),
                "Probe.about has \"to\" but its datatype is uri",
            ),
            (
                json!([{ "key": "about", "datatype": "link", "to": ["any", "Work"] }]),
                "\"any\" stands alone",
            ),
        ] {
            let refusal = propose(
                ctx,
                json!({ "classes": [{ "name": "Probe", "fields": fields }] }),
            )
            .err()
            .unwrap_or_else(|| panic!("accepted {fields}"));
            assert!(refusal.contains(expected), "{expected} not in {refusal}");
        }
    });
}

// ── item 4: traits ──────────────────────────────────────────────────────────

fn witnessed() -> Value {
    json!({
        "name": "Witnessed",
        "description": "Who claims it, and on what basis.",
        "fields": [
            { "key": "witness", "datatype": "string", "required": true },
            { "key": "basis", "datatype": "string", "required": true,
              "oneOf": ["explicit", "inferred", "scholarship"] },
            { "key": "basisRef", "datatype": "string" }
        ]
    })
}

#[test]
fn a_trait_puts_its_fields_in_every_class_that_uses_it() {
    with_graph(|ctx| {
        let proposed = ok(
            ctx,
            "propose_domain_ontology",
            json!({
                "traits": [witnessed()],
                "classes": [
                    { "name": "Mention", "uses": ["Witnessed"], "fields": [
                        { "key": "surface", "datatype": "string", "required": true }
                    ]},
                    { "name": "Inference", "uses": ["Witnessed"], "fields": [] }
                ]
            }),
        );
        for class in ["Mention", "Inference"] {
            let entry = catalog_entry(&proposed, class);
            assert_eq!(entry["uses"], json!(["Witnessed"]), "{entry}");
            assert_eq!(field(entry, "witness")["trait"], "Witnessed", "{entry}");
            assert_eq!(field(entry, "witness")["required"], true, "{entry}");
            assert_eq!(
                field(entry, "basis")["oneOf"],
                json!(["explicit", "inferred", "scholarship"])
            );
            let required = entry["jsonSchema"]["required"].to_string();
            assert!(required.contains("\"witness\""), "{entry}");
        }
        assert_eq!(
            proposed["traits"][0]["fields"],
            json!(["basis", "basisRef", "witness"])
        );
        assert_eq!(
            proposed["traits"][0]["usedBy"],
            json!(["Inference", "Mention"])
        );

        // The trait's fields are the class's for the write lane.
        written(
            ctx,
            json!([{ "kind": "Mention", "localId": "m1", "surface": "Sophokles",
                     "witness": "claude", "basis": "explicit" }]),
        );
        let refusal = refused_both_ways(
            ctx,
            json!([{ "kind": "Mention", "localId": "m2", "surface": "Sophokles",
                     "witness": "claude", "basis": "inferd" }]),
        );
        assert!(
            refusal.contains("(did you mean \"inferred\"?)"),
            "{refusal}"
        );
        let missing = write(
            ctx,
            json!([{ "kind": "Inference", "localId": "i1", "basis": "inferred" }]),
            false,
        );
        let missing = match missing {
            Err(error) => error,
            Ok(out) => {
                assert_eq!(out["ok"], false, "a missing trait field was written: {out}");
                out.to_string()
            }
        };
        assert!(missing.contains("witness"), "{missing}");

        // A later version changes the trait alone; the kept classes follow.
        let mut wider = witnessed();
        wider["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "key": "witnessedAt", "datatype": "dateTime" }));
        let next = ok(ctx, "propose_domain_ontology", json!({ "traits": [wider] }));
        assert_eq!(next["ontologyVersion"], "2", "{next}");
        field(catalog_entry(&next, "Inference"), "witnessedAt");

        for (args, expected) in [
            (
                json!({ "traits": [witnessed()], "classes": [
                    { "name": "Probe", "uses": ["Witnesed"], "fields": [] }
                ]}),
                "class Probe uses trait \"Witnesed\", which this ontology does not declare \
                 (did you mean \"Witnessed\"?)",
            ),
            (
                json!({ "traits": [witnessed()], "classes": [
                    { "name": "Probe", "uses": ["Witnessed"], "fields": [
                        { "key": "witness", "datatype": "string" }
                    ]}
                ]}),
                "class Probe defines field \"witness\", which trait Witnessed (that it uses) \
                 also defines",
            ),
            (
                json!({ "traits": [{ "name": "Sorted", "fields": [
                    { "key": "kind", "datatype": "string" }
                ]}], "classes": [
                    { "name": "Probe", "uses": ["Sorted"], "fields": [] }
                ]}),
                "trait Sorted field \"kind\": a field may not use a record key",
            ),
        ] {
            let refusal = propose(ctx, args.clone())
                .err()
                .unwrap_or_else(|| panic!("accepted {args}"));
            assert!(refusal.contains(expected), "{expected} not in {refusal}");
        }
    });
}

// ── the v5 example (plans/2026-12-08-tragoedie-trauerspiel/engine/e1) ─────

#[test]
fn the_v5_example_is_accepted_on_the_drama_graphs_state_and_holds_its_writers_to_it() {
    with_graph(|ctx| {
        // drama's classes the example links to: Person and Passage as v1 had
        // them (v1's other classes carried reserved keys), then v3 and v4.
        let v1 = fixture(DRAMA_V1);
        let kept: Vec<Value> = v1["classes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|class| class["name"] == "Person" || class["name"] == "Passage")
            .cloned()
            .collect();
        ok(ctx, "propose_domain_ontology", json!({ "classes": kept }));
        ok(ctx, "propose_domain_ontology", fixture(DRAMA_V3));
        ok(ctx, "propose_domain_ontology", fixture(DRAMA_V4));
        let v5 = ok(ctx, "propose_domain_ontology", fixture(DRAMA_V5));
        assert_eq!(v5["ontologyVersion"], "4", "{v5}");
        for class in ["Mention", "Citation", "Reading"] {
            let entry = catalog_entry(&v5, class);
            assert_eq!(field(entry, "basis")["trait"], "Witnessed", "{entry}");
        }
        assert_eq!(
            field(catalog_entry(&v5, "Reading"), "concerns")["to"],
            "any"
        );
        assert_eq!(
            field(catalog_entry(&v5, "Citation"), "citedWork")["to"],
            json!([catalog_entry(&v5, "Work")["iri"]])
        );

        let made = written(
            ctx,
            json!([
                { "kind": "Work", "localId": "gt", "title": "Die Geburt der Tragödie" },
                { "kind": "Passage", "localId": "tt-2-2", "inDivision": "urn:x:division",
                  "quote": "Wir werden viel für die ästhetische Wissenschaft gewonnen haben",
                  "documentId": "doc-tt", "blockId": "tt-2-2" }
            ]),
        );
        let (work, passage) = (&made[0], &made[1]);
        written(
            ctx,
            json!([{ "kind": "Citation", "localId": "c1", "inPassage": passage,
                     "citedWork": work, "fidelity": "altered",
                     "citoFunction": "http://purl.org/spar/cito/critiques",
                     "witness": "claude-fable-drama", "basis": "explicit" }]),
        );
        let refusal = refused_both_ways(
            ctx,
            json!([{ "kind": "Citation", "localId": "c2", "inPassage": passage,
                     "citedWork": passage, "fidelity": "altered",
                     "witness": "claude-fable-drama", "basis": "explicit" }]),
        );
        assert!(
            refusal.contains(&format!("citedWork <{passage}> is a Passage, not a Work")),
            "{refusal}"
        );
    });
}

// ── item 5: the descriptions say what the tools do ──────────────────────────

fn description(tool: &str) -> String {
    let catalog: Value = serde_json::from_str(CATALOG).expect("the catalog is JSON");
    catalog["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|entry| entry["name"] == tool)
        .and_then(|entry| entry["description"].as_str())
        .unwrap_or_else(|| panic!("no {tool} in the catalog"))
        .to_string()
}

fn words(text: &str) -> Vec<&str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
        .collect()
}

#[test]
fn propose_domain_ontology_names_every_reserved_key_the_engine_refuses() {
    with_graph(|ctx| {
        // The reserved keys, as the engine lists them in its refusal.
        let refusal = propose(
            ctx,
            json!({ "classes": [{ "name": "Probe", "fields": [
                { "key": "kind", "datatype": "string" }
            ]}]}),
        )
        .err()
        .expect("a field keyed kind");
        let reserved = listed_after(&refusal, "Reserved keys: ");
        assert!(reserved.len() >= 7, "{refusal}");
        for tool in ["propose_domain_ontology", "emporium_write"] {
            let text = description(tool);
            for key in &reserved {
                let key = key.trim_end_matches("_ref").trim_end_matches("Ref");
                assert!(
                    words(&text).iter().any(|word| word.starts_with(key)),
                    "{tool} does not name the reserved key {key}: {text}"
                );
            }
        }
        let text = description("propose_domain_ontology");
        for key in &reserved {
            assert!(
                words(&text).contains(key),
                "propose_domain_ontology does not name the reserved key {key}"
            );
        }
    });
}

#[test]
fn propose_domain_ontology_offers_and_describes_the_datatypes_it_takes() {
    with_graph(|ctx| {
        // The datatypes the compact form takes, as its refusal lists them.
        let refusal = propose(
            ctx,
            json!({ "classes": [{ "name": "Probe", "fields": [
                { "key": "x", "datatype": "nope" }
            ]}]}),
        )
        .err()
        .expect("an unknown datatype");
        let mut accepted = listed_after(&refusal, "is not one of ");
        accepted.sort_unstable();
        let catalog: Value = serde_json::from_str(CATALOG).unwrap();
        let tool = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "propose_domain_ontology")
            .unwrap();
        let mut offered: Vec<&str> = tool["inputSchema"]["properties"]["classes"]["items"]
            ["properties"]["fields"]["items"]["properties"]["datatype"]["enum"]
            .as_array()
            .expect("a datatype enum")
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();
        offered.sort_unstable();
        assert_eq!(accepted, offered, "{refusal}");
        let text = description("propose_domain_ontology");
        for datatype in &accepted {
            assert!(
                words(&text).contains(datatype),
                "propose_domain_ontology does not describe datatype {datatype}"
            );
        }
        for feature in ["oneOf", "link", "to", "traits", "uses"] {
            assert!(
                words(&text).contains(&feature),
                "propose_domain_ontology does not describe {feature}"
            );
        }
        let text = description("emporium_write");
        for feature in ["oneOf", "link", "dry_run", "batch", "uri"] {
            assert!(
                words(&text).contains(&feature),
                "emporium_write does not say {feature}"
            );
        }
    });
}

#[test]
fn edit_comment_describes_the_actions_and_the_id_it_requires() {
    with_graph(|ctx| {
        // Finding 11: the actions it takes and the id every action needs, as
        // the handler says them.
        let refusal = call(
            ctx,
            "edit_comment",
            json!({ "documentId": "d", "commentId": "c", "action": "create", "text": "x" }),
        )
        .err()
        .expect("action create");
        let actions = listed_after(&refusal, "action must be ")
            .into_iter()
            .map(|item| item.trim_start_matches("or ").trim())
            .filter(|item| !item.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(actions, ["set", "resolve", "delete"], "{refusal}");
        let text = description("edit_comment");
        for action in &actions {
            assert!(
                text.contains(&format!("action={action}")),
                "edit_comment does not describe action={action}: {text}"
            );
        }
        let refusal = call(
            ctx,
            "edit_comment",
            json!({ "documentId": "d", "action": "set", "text": "x" }),
        )
        .err()
        .expect("no comment id");
        assert!(refusal.contains("comment_id is required"), "{refusal}");
        assert!(
            words(&text).contains(&"commentId") && text.contains("every action needs"),
            "edit_comment does not say every action needs a commentId: {text}"
        );
    });
}
