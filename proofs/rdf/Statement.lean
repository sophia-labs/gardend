import Std

/-!
# A reported statement and its assertion

Anchor a query at each rdf:predicate binding. Expand the rdf:subject and
rdf:object values for this resource in this graph only. The second query
asks for an additional matching triple. No domain inference is assumed.
All lists may be empty. A list models an enumeration, never a set union.
-/

namespace Garden.Statement

variable {Term : Type}

structure Anchor (τ : Type) where
  graph : τ
  reifier : τ
  predicate : τ

structure Report (τ : Type) where
  atRecord : Anchor τ
  subject : τ
  object : τ

/-- The graph and the reifier are both lookup keys. An absent component
is represented by the empty list. -/
structure Data (τ : Type) where
  anchors : List (Anchor τ)
  subjects : τ → τ → List τ
  objects : τ → τ → List τ
  typed : τ → τ → Bool
  asserted : τ → τ → τ → τ → Bool

def rows (d : Data Term) (typed : Bool) (a : Anchor Term) : List (Report Term) :=
  if typed && !d.typed a.graph a.reifier then []
  else (d.subjects a.graph a.reifier).flatMap fun s =>
    (d.objects a.graph a.reifier).map fun o => ⟨a, s, o⟩

def described (d : Data Term) (typed : Bool) : List (Report Term) :=
  d.anchors.flatMap (rows d typed)

def assertedHere (d : Data Term) (r : Report Term) : Bool :=
  d.asserted r.atRecord.graph r.subject r.atRecord.predicate r.object

def verified (d : Data Term) (typed : Bool) :=
  (described d typed).filter (assertedHere d)

theorem described_iff (d : Data Term) (t : Bool) (a : Anchor Term) (s o : Term) :
    (⟨a,s,o⟩ : Report Term) ∈ described d t ↔
    a ∈ d.anchors ∧ (t = true → d.typed a.graph a.reifier = true) ∧
    s ∈ d.subjects a.graph a.reifier ∧ o ∈ d.objects a.graph a.reifier := by
  rw [described, List.mem_flatMap]
  constructor
  · rintro ⟨a', h, hr⟩
    unfold rows at hr
    split at hr
    · simp at hr
    next condition =>
      rw [List.mem_flatMap] at hr
      obtain ⟨s', hs, ho⟩ := hr
      obtain ⟨o', hobj, eq⟩ := List.mem_map.mp ho
      cases eq
      exact ⟨h, by simpa using condition, hs, hobj⟩
  · rintro ⟨ha, ty, hs, ho⟩
    refine ⟨a, ha, ?_⟩
    have no : ¬(t && !d.typed a.graph a.reifier) = true := by simpa using ty
    rw [rows, ite_eq_right no]
    exact List.mem_flatMap.mpr ⟨s, hs, List.mem_map.mpr ⟨o, ho, rfl⟩⟩

theorem verified_iff (d : Data Term) (t : Bool) (r : Report Term) :
    r ∈ verified d t ↔
    r ∈ described d t ∧
    d.asserted r.atRecord.graph r.subject r.atRecord.predicate r.object = true :=
  List.mem_filter

/-- The answer to the description-only query is independent of every
assertion, including an assertion about the same triple in another graph. -/
theorem no_entailment (d : Data Term) (t : Bool) (facts : Term → Term → Term → Term → Bool) :
    described {d with asserted := facts} t = described d t := rfl

theorem reported_only (d : Data Term) (t : Bool) (r : Report Term)
    (no : d.asserted r.atRecord.graph r.subject r.atRecord.predicate r.object = false) :
    r ∉ verified d t := by
  simp [verified_iff, no]

/-- A multi-valued description contributes the product required by a BGP,
including when two different resources describe the very same triple. -/
theorem cardinality (d : Data Term) (a : Anchor Term) :
    (rows d false a).length =
    (d.subjects a.graph a.reifier).length * (d.objects a.graph a.reifier).length := by
  simp [rows, List.length_flatMap]
  generalize d.subjects a.graph a.reifier = ss
  induction ss with
  | nil => simp
  | cons _ _ ih => simp [ih, Nat.add_mul, Nat.add_comm]

/- RDF 1.2. A stream of objects can contain non-triple terms (none).
For a triple term the observed graph and reporting resource are retained.
The optional additional triple pattern tests membership in that graph.
This model assumes that the index returns the anchored quads faithfully. -/
def accept (d : Data Term) (check : Bool) (r : Report Term) : Bool :=
  !check || assertedHere d r

def scan (d : Data Term) (check : Bool) (xs : List (Option (Report Term))) :=
  xs.filterMap (fun item => item.filter (accept d check))

theorem reports_all (d : Data Term) (xs : List (Option (Report Term))) :
    scan d false xs = xs.filterMap id := by
  induction xs with
  | nil => rfl
  | cons x tail ih =>
    cases x <;> simp [scan, accept] at * <;> exact ih

/-- Filtering at each anchor gives exactly the bag and order of a
separate graph membership test on the full list of reports. -/
theorem assertions_exact (d : Data Term) (xs : List (Option (Report Term))) :
    scan d true xs = (xs.filterMap id).filter (assertedHere d) := by
  induction xs with
  | nil => rfl
  | cons x tail ih =>
    cases x with
    | none => exact ih
    | some r =>
      unfold scan at *
      rw [List.filterMap_cons, List.filterMap_cons]
      cases e : assertedHere d r <;> simp [accept, Option.filter, e] <;>
        simpa [Option.filter, accept] using ih

theorem other_graph_irrelevant (d d' : Data Term) (r : Report Term)
    (same : d.asserted r.atRecord.graph = d'.asserted r.atRecord.graph) :
    accept d true r = accept d' true r := by
  simp [accept, assertedHere, same]

#print axioms reports_all
#print axioms assertions_exact
#print axioms other_graph_irrelevant
#print axioms described_iff
#print axioms verified_iff
#print axioms no_entailment
#print axioms reported_only
#print axioms cardinality
end Garden.Statement
