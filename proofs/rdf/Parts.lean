import Std

/-!
A report key is a graph name and a reifier, with RDF term equality on
both components. For each property the prefix index and the point index
store permutations of the same facts. Restrict either one to a single
report and binary object order is the same. The proofs need these two
physical properties but no order on hash table keys. The order used
below is an engine invariant for paging, not a public SPARQL sort.
-/

namespace Garden.Parts

variable {Key Value Anchor Output : Type} [DecidableEq Key]

def probe (k : Key) (rows : List (Key × Value)) :=
  rows.filterMap fun row => if row.1 = k then some row.2 else none

/-- Front to back insertion, appending to one bucket. -/
def push (table : Key → List Value) (row : Key × Value) :=
  fun k => if row.1 = k then table k ++ [row.2] else table k

def build (rows : List (Key × Value)) :=
  rows.foldl push (fun _ => [])

theorem append_probe (rows : List (Key × Value)) (old : Key → List Value) (k : Key) :
    (rows.foldl push old) k = old k ++ probe k rows := by
  induction rows generalizing old with
  | nil => simp [probe]
  | cons row more ih =>
    rw [List.foldl_cons, ih]
    by_cases eq : row.1 = k <;> simp [probe, push, eq]

theorem per_key (rows : List (Key × Value)) (k : Key) :
    build rows k = probe k rows := by
  simp [build, append_probe]

/-- A predicate-major side scan returns the same ordered column as a
graph/subject/predicate point lookup, even in the presence of ties. -/
theorem same_order (side points : List (Key × Value)) (k : Key)
    (le : Value → Value → Prop) (anti : ∀ a b, le a b → le b a → a = b)
    (same : side.Perm points)
    (side_order : (probe k side).Pairwise le)
    (point_order : (probe k points).Pairwise le) :
    build side k = probe k points := by
  rw [per_key]
  exact List.Perm.eq_of_pairwise (fun a b _ _ => anti a b) side_order point_order
    (same.filterMap _)

/-- Omitting object buckets with no subject is exact, even though that
particular column cannot then answer a query about objects alone. -/
theorem skip_orphan (subjects objects : List Value) (emit : Value → Value → List Output) :
    subjects.flatMap (fun s => (if subjects.isEmpty then [] else objects).flatMap (emit s)) =
      subjects.flatMap (fun s => objects.flatMap (emit s)) := by
  cases subjects <;> rfl

/-- A complete switch at any boundary preserves the whole ordered bag.
None represents a budget refusal or a disabled index. No incomplete
table may be supplied to the indexed branch. -/
def switch (anchors : List Anchor) (n : Nat)
    (direct : Anchor → List Output) (prepared : Option (Anchor → List Output)) :=
  (anchors.take n).flatMap direct ++
    (anchors.drop n).flatMap (prepared.getD direct)

theorem switch_exact (anchors : List Anchor) (n : Nat)
    (direct : Anchor → List Output) (prepared : Option (Anchor → List Output))
    (complete : ∀ plan ∈ prepared, ∀ a, plan a = direct a) :
    switch anchors n direct prepared = anchors.flatMap direct := by
  have eq : prepared.getD direct = direct := by
    cases prepared with
    | none => rfl
    | some plan => exact funext (complete plan rfl)
  rw [switch, eq, ← List.flatMap_append, List.take_append_drop]

theorem same_page (anchors : List Anchor) (n offset limit : Nat)
    (direct : Anchor → List Output) (prepared : Option (Anchor → List Output))
    (complete : ∀ plan ∈ prepared, ∀ a, plan a = direct a) :
    ((switch anchors n direct prepared).drop offset).take limit =
      ((anchors.flatMap direct).drop offset).take limit := by
  rw [switch_exact _ _ _ _ complete]

#print axioms append_probe
#print axioms per_key
#print axioms same_order
#print axioms skip_orphan
#print axioms switch_exact
#print axioms same_page

end Garden.Parts
