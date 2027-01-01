# Reading a Garden from an RDF client

A research group has a Garden called `letters`. One edition reports a date,
another supplies a different date, and an editor wants to compare them in a
Python notebook. The **Garden ID** in the URL selects their workspace. The
**named graph IRIs** used by the query select sources inside it.

Use a credential with read access to the Garden. A graph-limited key is
sufficient. Keep the key out of URLs, saved queries, notebook cells and
shell history. Use POST for sensitive questions. GET puts the query in a
URL, where it may be logged.

## First query

Install RDFLib in your analysis environment. On a standalone server use the
local API URL from the profile's `loopback.json`. On hosted Sophia select
the graph in the key's allowlist, grant `graphs.read`, and use the workspace
owner from the graph address. The example prints the first ten graph names
in lexical order. It writes nothing.

```python
import re
from getpass import getpass
from urllib.parse import quote
from rdflib.plugins.stores.sparqlstore import SPARQLStore

garden = quote(input("Garden ID > "), safe="")
owner = input("Hosted owner, e.g. user:..., or blank for local > ").strip()
if owner:
    if not re.fullmatch(r"(user|organization|service|agent):[a-zA-Z0-9_.@:-]+", owner):
        raise ValueError("Use the owner from the graph address")
    url = f"https://api.garden.sophia-labs.com/o/{owner}/g/{garden}/sparql"
else:
    base = input("Local API URL from loopback.json > ").rstrip("/")
    if not re.fullmatch(r"http://127\.0\.0\.1:[0-9]+", base):
        raise ValueError("This example expects the local IPv4 loopback API")
    url = f"{base}/api/rdf/{garden}/sparql"
reader = SPARQLStore(
    query_endpoint=url, method="POST", returnFormat="json",
    headers={"Authorization": "Bearer " + getpass("Read key > ")},
)
try:
    for row in reader.query("SELECT DISTINCT ?g { GRAPH ?g {} } ORDER BY ?g LIMIT 10"):
        print(row[0])
finally:
    reader.close()
```

Replace the query with the [statement comparison](rdf-pages.md) to distinguish
a report, an assertion in the reporting source and a match elsewhere. Pick a
specific source before counting across editions. A SELECT over the default graph
alone may have no rows in a Garden where all your statements are in named graphs.

## HTTP operations

| Request | Required scope | Response |
|---|---|---|
| GET `/api/rdf/{id}/sparql` without parameters | `rdf.query` | [Service description](https://www.w3.org/TR/sparql11-service-description/) with the local endpoint and formats |
| GET with `query=` or POST a form or direct query to the same path | `rdf.query` | SELECT, ASK, CONSTRUCT, DESCRIBE |
| GET or HEAD `/api/rdf/{id}/data?graph=urn%3Aedition%3A2` | `rdf.dump` | Triples of this one named graph |
| GET or HEAD `/api/rdf/{id}/data?default` | `rdf.dump` | Triples of the default graph |

The table gives local addresses and scopes. Hosted addresses use the same
operations at `/o/{owner}/g/{id}/sparql` and `/o/{owner}/g/{id}/rdf/data`.
From a hosted client never append a second `/api/rdf/{id}`. The private alias
results in a service description with the externally reachable address.

Use a single bearer header. A hosted session or graph-limited read key must
reach the named workspace with at least Viewer access. An MCP-only key
cannot use these endpoints. Private roles, the owner's identity and the
workspace generation are resolved before the cell constructs the path.
The engine requires its lease and checks the bound graph and operation
again. A public link or a direct engine path cannot opt in. Locally, an
optional door address and the token's graph set must also agree with the path.

- [Base IRI](https://www.w3.org/TR/sparql11-protocol/#base-iri). A
  relative IRI in a query resolves against the authorized service URL,
  without the query string. The HTTP Host header does not supply the
  address. An explicit `BASE` in the query takes precedence. A relative
  `BASE` resolves against the service URL first. Use absolute IRIs when
  moving a query between workspaces.
- [Query protocol](https://www.w3.org/TR/sparql11-protocol/#query-operation).
  Submit exactly one UTF-8 query. A form uses
  `application/x-www-form-urlencoded` and a `query` field. A direct POST
  uses `application/sparql-query` with the query as its entire body.
  A GET uses URL-encoded parameters. For long or sensitive text prefer POST.
- [Protocol datasets](https://www.w3.org/TR/sparql11-protocol/#dataset).
  Repeating `default-graph-uri` or `named-graph-uri` adds a graph to that role.
  Supplying any graph parameter **replaces both** lists in the query. The
  omitted role is empty. Names must be absolute IRIs. Only local data can
  match. No remote graph is fetched. The server disables external SERVICE
  on this endpoint.
- [Graph Store reads](https://www.w3.org/TR/sparql11-http-rdf-update/).
  Select one graph by an indirect URI. The presence check and iterator share
  an immutable view. An empty existing graph returns 200 and zero triples.
  The default exists even if empty. A missing named graph returns 404.
  HEAD omits the body and observes the same limits. These routes provide no
  update operation or Graph Store writes.
- [Content negotiation](https://www.rfc-editor.org/rfc/rfc9110.html#section-12.5.1).
  Request a format using Accept. A more specific exclusion beats a wildcard.
  Query parameters `format`, `output` and `results` are tolerated for client
  compatibility. The HTTP header selects the response. Responses use
  `Cache-Control: private, no-store`, `Vary: Accept` and `nosniff`.

| Family | Default | Alternatives |
|---|---|---|
| SELECT / ASK | `application/sparql-results+json` | `application/sparql-results+xml`, `text/tab-separated-values`, `text/csv` |
| Graph / service description | `application/n-triples` | `text/turtle`, `application/rdf+xml` |

Prefer JSON or TSV when term kinds matter. CSV loses type information.
Some RDF terms have no representation in RDF/XML. Prefer Turtle or
N-Triples for triple terms. Support for RDF 1.2 terms varies across clients.

## Limits and errors

The existing [admitted read](sparql-admission-and-cancellation.md) owns
the deadline, cancellation, lifecycle lease, seed and row limit. Query string
and body together are limited to 1 MiB. There is room for 1,024 distinct
dataset entries across the two roles. A reply fits in 16 MiB and respects
the configured row or triple ceiling. Fixed-size service metadata is
independent of the data row ceiling.

A malformed request or query is rejected with 400. Authentication and
authorization failures use 401 and 403. Incompatible Accept yields 406,
an oversized input 413, an unsupported request type 415. A result that
exceeds either ceiling yields 422 with an error and **no partial result**.
Narrow the query or use the existing cursor on `POST /api/sparql/query`.
The native JSON contract and the SPARQL Protocol have different envelopes.

## Merging sources

Consider `SELECT ?title FROM <urn:a> FROM <urn:b> { ?s <urn:title> ?title }`.
If both sources state the identical triple it contributes once. If two
different subjects carry the same title, that title still appears twice.
Merging after projection would get this wrong.

[SPARQL §13.2](https://www.w3.org/TR/sparql11-query/#specifyingDataset)
requires an RDF merge. The native and protocol read paths use
[the merge iterator](../src-tauri/vendor/oxigraph/src/sparql/default_merge.rs)
when more than one source supplies the default graph. The iterator opens a
source at a time. Only a matching earlier source can suppress a ground
triple. A path can cross sources through a shared IRI.

* Keep the first two source indices that actually contributed new ground
  matches to this pattern. Wait until each source is exhausted. A graph
  with no matches, or one that only repeated earlier matches, adds nothing
  to the union being tested. When a third contributes, the subject,
  predicate and object range covers the entire earlier prefix.
* With three or more selected sources, share up to 4,096 exact IRI
  triple witnesses across scans of this snapshot. A witness is the three
  store identifiers and one source index. An earlier index proves the
  match. The same or a later index falls back to the ordinary test. Until
  the table fills, a first observation cannot have matched an earlier
  source in this scan. Each entry keeps its original source index for
  the rest of the query.
  At capacity, a missing key also goes through the ordinary test. The
  table retains at most 256 KiB of keys and indices per query, plus
  allocator and hash table overhead. Literal objects and nested triples
  bypass the table.
* The [merge model](../proofs/rdf/Merge.lean) proves prefix coverage,
  stream preservation and the witness rule. It assumes stable membership
  and that the scan has visited all earlier matches. The tests exercise
  reordered sources, joins, literal values, nested blank nodes and
  duplicate results on either side of the table limit.

Run `python3 scripts/bench-default-merge.py "$NEW" --reference "$BASE"
--records 8192` with two headless builds. Repeat with `--reverse` and a
smaller input. Each case checks the answer against the generated facts
before recording its time. The benchmark disables the disk page cache.

Blank nodes have query-local representatives keyed by source and label,
including when nested inside a triple term. They can join within their
source and cannot join another source by accident. This takes memory
proportional to the distinct blank nodes encountered during the query.
Original named-graph reads still see the original terms. The merge produces
no persistent terms or entries. The rule applies to reads with an explicit
default dataset. Update evaluation, an explicit union setting and a single
default source retain their prior behavior.

## Serializing and repeating SELECTs

For an eligible named-graph range or reification join, the reader passes
borrowed RDF terms, in projection order, to the standard W3C serializer.
Only the bounded answer bytes are retained. A lookahead after the last
permitted row distinguishes a complete result from one that exceeds
the limit. No partial document reaches the client. Aggregates can use
the [same counting rules](rdf-pages.md#counting-reports-and-witnesses)
as a page request. Any explicit protocol dataset keeps the general
evaluator.

After authorization, only complete results of the same stable SELECT shapes
described in [the page guide](rdf-pages.md) may use the existing anonymous
page files. The key includes the selected media type and the row ceiling.
Requests with a protocol dataset override always bypass this optimization.
A complete Graph Store read can reuse a separate frame keyed by graph id,
storage revision, selected graph IRI (empty for the default graph), media
type and row ceiling. The representation namespace separates graph bytes
from table bytes. Graph absence, errors, partial results, other queries
and service descriptions bypass the cache. The server checks authorization
before lookup and cancellation on a hit.
An eligible response must also fit the existing 8 MiB
raw and 1 MiB compressed frame limits. Skip responses below 8 KiB except
for counts. All readers share the same file and storage budgets. A cache
loss affects performance only.

## Reproduction

Use the pinned [W3C checkout](rdf-pages.md#independent-results) and a new
release build. The protocol test starts disposable profiles with random
keys and the standard clients RDFLib and SPARQLWrapper. It checks the
query part of the W3C Protocol manifest, three service description cases
and twelve GET or HEAD steps in the indirect Graph Store manifest. Native
updates prepare the required states for those reads. The checker never
credits setup as passing W3C update, Graph Store mutation or full sequence
tests. The
[hosted model](../proofs/rdf/HostedRead.lean) proves the composition of
two admission decisions under verified credential, routing and transport
assumptions. In the cloud checkout, replay its traces against the Worker
with `node tools/check-rdf-model.mjs` from `cloudflare/door`. The model
cannot establish the implementation of the network, ACL or query evaluator.

```sh
scripts/buildbox test -p garden-engine -p garden-app -- sparql_protocol:: rdf_pages:: selfhost_sparql_paging_tests::
scripts/check-sparql-admission.sh
node parity/check-cell-graph-boundary.mjs
node parity/check-surface-inventory.mjs
scripts/check-rdf-page-models
scripts/buildbox build --release
uv run scripts/check-sparql-protocol.py "$GARDEN_BIN" "$SUITE"
```

For a comparison, use [Apache Jena Fuseki](https://jena.apache.org/download/)
with Java 21. The script creates fresh, disk-backed TDB2 and Garden stores
from the same generated records, then reopens them in separate processes.
It compares SELECT variable order, RDF term kinds and row multisets over
the same direct POST and JSON transport. The stores have different internal
metadata. The measured queries select the generated vocabulary or graphs.

```sh
python3 scripts/compare-sparql.py "$GARDEN_BIN" "$JAVA" "$FUSEKI_JAR"
python3 scripts/compare-sparql.py "$GARDEN_BIN" "$JAVA" "$FUSEKI_JAR" --reverse --embedded
python3 scripts/compare-sparql.py "$GARDEN_BIN" "$JAVA" "$FUSEKI_JAR" --witnesses --repeats 3
```

The first measured query can also pay for store open, seed checks and JVM
warmup. Repeated measurements include receiving the whole response. The
result comparison runs outside that timer. An isolated run is useful for
diagnosis. It cannot establish general database parity.

The [Lean protocol model](../proofs/rdf/Protocol.lean) checks workspace
binding, dataset override, missing and empty graphs, all-or-nothing writes to
a bounded reply and content preference. [Merge](../proofs/rdf/Merge.lean)
checks nested blank scoping, round trips, duplicate elimination and projection
multiplicity. [PageCache](../proofs/rdf/PageCache.lean) includes representation
separation. These models assume correct decoding, a consistent snapshot and
faithful term and index operations. The HTTP adapter, parser, authorization
implementation, serializers and index probes require their separate tests.

### What an optional source can see

Suppose a catalogue supplies titles. A second graph lists prices by
book. Return every title, showing a price only under a condition.

```sparql
SELECT ?title ?price WHERE {
  GRAPH <urn:catalogue> { ?book <urn:title> ?title }
  OPTIONAL {
    GRAPH <urn:offers> { ?book <urn:price> ?price }
    FILTER (?title = "II")
  }
}
```

Here the left join tests the combined row. If the second title has a
price it appears. Add braces **around the graph and its filter together**.

```sparql
  OPTIONAL {
    {
      GRAPH <urn:offers> { ?book <urn:price> ?price }
      FILTER (?title = "II")
    }
  }
```

The inner group has no binding for `?title`. It supplies no rows. Every
catalogue entry remains, with no price. A misplaced binding can look
like additional evidence from another source.

[SPARQL 1.1 §18.2.2](https://www.w3.org/TR/sparql11-query/#convertGraphPattern)
translates optional patterns before removing empty joins. Spargebra
eliminates those joins while parsing. Keep the condition belonging to
the current group separate until we know if that group is optional.
When printing the algebra, give local filters their own braces. Keep
the join condition in the OPTIONAL group.

[OptionalScope.lean](../proofs/rdf/OptionalScope.lean) compares the two
orders of translation for groups, conjunction and local filters. The
proof uses lists of solutions and preserves repeated rows. It assumes
the empty solution is a join identity. It models neither SPARQL token
syntax nor the evaluator. The [protocol tests](../src-tauri/crates/garden-engine/src/sparql_protocol/tests/scope.rs)
evaluate the original and printed queries in memory and on disk. The
[WASM check](../browser/check.py) distinguishes the two forms with
a deliberately one-sided binding.
