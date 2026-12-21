# Modified copy of spareval 0.2.6

From the Oxigraph project, released under MIT OR Apache-2.0. Upstream
[crate](https://crates.io/crates/spareval/0.2.6) SHA-256
c8eab80b96dc836e4cf8fda72daa67ccc0244dc5303be5d4566e8fd04adbdde5.
The two license texts accompany this copy.

Gardend changes the evaluation contexts in src/lib.rs, src/eval.rs
and src/expression.rs. A term bound in a solution or supplied as a
constant has a spelling and a datatype. STR and DATATYPE inspect that
term directly when available. For an expression yielding a new value
the evaluation path still uses the computed value. Triple patterns
and constructors preserve the object. MIN, MAX and SAMPLE carry an
input term. Distinct SUM and AVG collect distinct bound terms before
coercion. Only the browser manifest selects this copy.

The labelled BNODE constructor allocates fresh nodes in a per-solution
map, distinct from dataset labels and from other solution mappings.
The argument can be any simple string, including spaces.
