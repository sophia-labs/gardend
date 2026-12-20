# Importing sources without merging them

Suppose a library catalogue records “001” as a letter's shelfmark.
An editor cites that entry without vouching for the shelfmark. Keep the
two sources separate and the zeroes in the label.

A **Garden** selects one authorized workspace. The default graph and
every **named graph** below live inside it. Loading a dataset adds to
that workspace. It neither creates a team permission nor grants access
to a workspace named by an IRI.

## Check the reader and writer

A private writer needs the existing `rdf.load` operation and permission
to edit this Garden. A read-only key or a viewer grant cannot import.
The [SPARQL endpoint](sparql-read-protocol.md) only reads.

Before sending a dataset, check `tools/list` for the two boolean properties
on `rdf_load`, or the deployed OpenAPI schema for `POST /api/rdf/load`.
An older server may ignore unknown fields. A receipt arrives too late to
choose a storage policy.

Here is one request body for that operation or the MCP tool arguments.
For clarity the four N-Quads lines are in one JSON string.

```json
{
  "graphId": "letters",
  "format": "application/n-quads",
  "preserveGraphs": true,
  "rejectNormalizedLiterals": true,
  "data": "<urn:project> <urn:label> \"Letters\" .\n<urn:letter> <urn:shelfmark> \"001\" <urn:catalogue> .\n<urn:entry> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( <urn:letter> <urn:shelfmark> \"001\" )>> <urn:notes> .\n<urn:entry> <http://www.w3.org/ns/prov#wasDerivedFrom> <urn:catalogue> <urn:notes> ."
}
```

Verify the result with a query. The report is in `urn:notes`, the evidence
in `urn:catalogue` and the project label in the default graph. With just
the lines above the result has one row.

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX prov: <http://www.w3.org/ns/prov#>
SELECT ?report ?source ?mark WHERE {
  <urn:project> <urn:label> "Letters" .
  GRAPH <urn:notes> {
    ?report rdf:reifies <<( <urn:letter> <urn:shelfmark> ?mark )>> .
    ?report prov:wasDerivedFrom ?source .
  }
  GRAPH ?source { <urn:letter> <urn:shelfmark> ?mark }
}
```

The two patterns inside `urn:notes` can still match if the catalogue
has withdrawn its assertion. The last line asks for independent evidence
in that very source. A graph name alone does not prove authorship.

## What the switches mean

| Input | Effect |
|---|---|
| Neither switch | Existing single-graph load into the user layer or explicit `targetGraphIri`. An embedded named graph is an error. |
| `preserveGraphs: true` | Keep the default graph and all named graph memberships carried by the parsed quads. Mutually exclusive with `targetGraphIri`. The same reserved-name policy applies to every destination. |
| `rejectNormalizedLiterals: true` | Compare each parsed literal to its round trip through the store's term encoder before inserting any input quad. Reject the request at the first changed literal, including one nested in a triple term. Works with either graph policy. |

For multipart `POST /graphs/{graph_id}/imports/rdf`, supply the UTF-8
`file` and optionally its `format`. Use the same option names as individual
text fields, once each, containing `true` or `false`. Check the job status
and its result. The server releases the temporary upload even if a later
option is invalid. JSON and MCP take booleans.

- **`quadCount`** is the resulting **store total**, including pre-existing
  data. Inserting a duplicate leaves membership unchanged.
- **`datasetMode`** appears as true for a dataset import. The import
  adds quads to each destination. N-Quads cannot express an empty graph.
  The quad loader makes no promise to create empty names from other formats.
- **`checkedLiterals`** counts parsed occurrences before set deduplication,
  including duplicates. It appears only when the check ran.
- Blank node identity is shared across graphs in the **same input**.
  The loader renames blank nodes separately on each import. Use IRIs for
  stable references across files or retried requests.

The check compares RDF terms after parsing. It does not preserve source
bytes, comments, prefixes, escaping or a lexical change already made by
the parser. Archive the original source separately if those are evidence.
An untyped string `"001"` stays a string. A value such as
`"001"^^<http://www.w3.org/2001/XMLSchema#integer>` may come back as
`"1"^^<http://www.w3.org/2001/XMLSchema#integer>`. The check refuses that
input. It does not silently rewrite the datatype or change earlier imports.

The [preflight](../src-tauri/crates/garden-engine/src/rdf_service/load_options.rs)
uses an in-memory store, a different subject per literal and batches of
up to 256 literals or 256 KiB of lexical, language and datatype text plus
one final term. The input itself and the ordinary write transaction still
consume memory. This is an extra validation pass. Both options default
to false.

## Verification

```sh
python3 scripts/check-rdf-load.py /path/to/gardend --rows 20000
```

The check uses a new temporary local profile, exercises JSON, MCP and
multipart loads, and reopens the database. It refuses graph flattening,
protected destinations, changed spellings and invalid fields. The
[model](../proofs/rdf/DatasetLoad.lean) proves the batch check, the
graph-membership condition and rejection of the whole input given a
term encoder and a graph policy. It assumes the actual parser, encoder,
transaction, authorization and I/O satisfy their interfaces.
