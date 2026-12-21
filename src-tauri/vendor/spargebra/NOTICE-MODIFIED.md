# Modified copy of spargebra 0.4.6

The original source is the spargebra 0.4.6 crate (Oxigraph commit
45e892308368d8b2c271d06dc04de17dfb6de80f, directory lib/spargebra).
The MIT and Apache-2.0 license texts are from that commit. Garden commit
6a0e902 imports the unmodified sources. The crate archive has SHA-256
46715eb957d1fe960cbbc0b713da8f78e2cb19df315b48fb09c9467a1c84f656.

Changes to `src/parser.rs` preserve the GROUP BY restriction on
an explicit SELECT *. Give CONSTRUCT, DESCRIBE and ASK their own scope
for aggregates in HAVING and ORDER BY. Those result forms can group
solutions before evaluating trailing VALUES. A grouped SELECT can reference
an earlier alias in a later expression. In shared expression syntax,
respect the longest IRIREF token, reject nested aggregates in a group,
and limit expression triple term subjects to IRIs and variables.

When upgrading the parser, run the grouped query tests in
`garden-engine/src/rdf_pages/tests.rs` and the W3C graph, bindings, triple term
and syntax manifests.
Remove this patch when upstream accepts those queries with the same results.

Match the boolean keywords TRUE and FALSE case-insensitively. This rule
does not apply to the contents of quoted RDF literals or to the letter
`a` used for rdf:type. See the W3C case-insensitive-booleans query.

In `src/parser.rs`, keep filters of the immediate OPTIONAL group separate
from filters of nested groups and subqueries. In `src/algebra.rs`, print
local filters with braces so parsing the text again retains their scope.
Run the W3C optional-filter examples, including `expr-5.rq`, and the
`sparql_protocol::tests::scope` evaluation and round-trip tests.
