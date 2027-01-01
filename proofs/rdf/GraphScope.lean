import Std

/-!
# Joining a GRAPH variable

The list of visible names comes from the effective dataset. Name equality is
RDF term identity. An inner solution has an optional binding for the GRAPH
variable and an arbitrary payload for its other variables. A list records all
multiplicities. Evaluation order here witnesses bag equality, without imposing
a SPARQL result order.

The equations below apply after deciding which inner groups are independent
of the active graph and choosing a fresh variable. These decisions, algebra
translation, and the underlying evaluator are tested separately in Rust.
-/

namespace Garden.GraphScope

variable {Term Payload : Type} [DecidableEq Term]

abbrev Row (τ σ : Type) := Option τ × σ

def bindName (g : Term) (r : Row Term Payload) : Option (Term × Payload) :=
  match r.1 with
  | none => some (g, r.2)
  | some x => if x = g then some (x, r.2) else none

/-- SPARQL 1.1 §18.6. Evaluate first, then join the graph name. -/
def graph (visible : List Term) (eval : Term → List (Row Term Payload)) :=
  visible.flatMap fun g => (eval g).filterMap (bindName g)

/-- Natural join of the names from GRAPH ?g {} with a fixed inner bag. -/
def joinNames (visible : List Term) (inner : List (Row Term Payload)) :=
  visible.flatMap fun g => inner.filterMap (bindName g)

theorem independent (visible : List Term) (eval : Term → List (Row Term Payload))
    (inner : List (Row Term Payload)) (same : ∀ g ∈ visible, eval g = inner) :
    graph visible eval = joinNames visible inner := by
  induction visible with
  | nil => rfl
  | cons g more ih =>
    simp only [graph, joinNames, List.flatMap_cons]
    rw [same g (by simp), ← graph, ← joinNames, ih (fun h m => same h (by simp [m]))]

/-- The fresh variable labels every solution with its graph, leaving the
OPTIONAL's own binding unresolved until after the left join. -/
def tag (visible : List Term) (eval : Term → List (Row Term Payload)) :=
  visible.flatMap fun g => (eval g).map (fun r => (g, r))

def compatible (t : Term × Row Term Payload) : Bool :=
  t.2.1.isNone || decide (t.2.1 = some t.1)

def project (t : Term × Row Term Payload) : Term × Payload := (t.1, t.2.2)

def late (visible : List Term) (eval : Term → List (Row Term Payload)) :=
  ((tag visible eval).filter compatible).map project

theorem one_graph (g : Term) (rows : List (Row Term Payload)) :
    (((rows.map (fun r => (g, r))).filter compatible).map project) =
    rows.filterMap (bindName g) := by
  induction rows with
  | nil => rfl
  | cons r more ih =>
    obtain ⟨v, p⟩ := r
    cases v with
    | none => simp [compatible, project, bindName] at *; exact ih
    | some x =>
      by_cases h : x = g
      · subst x
        simp [compatible, project, bindName] at *
        exact ih
      · simp [compatible, bindName, h] at *
        exact ih

/-- Includes successful OPTIONALs with conflicting bindings. They are
dropped, without synthesizing an unbound row for the left input. -/
theorem late_exact (visible : List Term) (eval : Term → List (Row Term Payload)) :
    late visible eval = graph visible eval := by
  induction visible with
  | nil => rfl
  | cons g more ih =>
    simp only [late, tag, graph, List.flatMap_cons, List.filter_append,
      List.map_append, one_graph] at *
    rw [ih]

theorem visible_only (visible : List Term) (eval : Term → List (Row Term Payload))
    (g : Term) (p : Payload) (found : (g, p) ∈ late visible eval) :
    g ∈ visible ∧ ((none, p) ∈ eval g ∨ (some g, p) ∈ eval g) := by
  rw [late, List.mem_map] at found
  obtain ⟨⟨h, v, q⟩, ok, eq⟩ := found
  cases eq
  obtain ⟨mem, pass⟩ := List.mem_filter.mp ok
  obtain ⟨g', vg, tagged⟩ := List.mem_flatMap.mp mem
  obtain ⟨row, here, same⟩ := List.mem_map.mp tagged
  cases same
  simp [compatible] at pass
  exact ⟨vg, by rcases pass with rfl | rfl <;> simp [here]⟩

theorem no_fallback (g x : Term) (p : Payload) (conflict : x ≠ g) :
    late [g] (fun _ => [(some x, p)]) = [] := by
  simp [late_exact, graph, bindName, conflict]


/-- A sorted bag before slicing. Each input is already ordered by the
subquery evaluator. Add the private name to each input row, then execute
OFFSET and LIMIT inside the loop. -/
def localSlice (visible : List Term) (ordered : Term → List (Row Term Payload))
    (start size : Nat) :=
  let tagged := visible.flatMap fun g =>
    (((ordered g).map fun r => (g, r)).drop start).take size
  (tagged.filter compatible).map project

theorem slice_exact (visible : List Term) (ordered : Term → List (Row Term Payload))
    (start size : Nat) :
    localSlice visible ordered start size =
      graph visible (fun g => ((ordered g).drop start).take size) := by
  rw [← late_exact]
  simp only [localSlice, late, tag, List.map_take, List.map_drop]

/-- A scalar expression sees just the public columns of its row. The
definition covers arbitrary deterministic filters and sort expressions.
The particular comparison (including its policy on ties) is a parameter. -/
def selectHere (rows : List (Row Term Payload))
    (keep : Row Term Payload → Bool)
    (le : Row Term Payload → Row Term Payload → Bool)
    (start size : Nat) :=
  (((rows.filter keep).mergeSort le).drop start).take size

omit [DecidableEq Term] in
/-- Tagging a source before scalar filtering, sorting and slicing leaves
the ordered bag for that source unchanged, even with equal sort keys. -/
theorem scalar_carrier (g : Term) (rows : List (Row Term Payload))
    (keep : Row Term Payload → Bool)
    (le : Row Term Payload → Row Term Payload → Bool)
    (start size : Nat) :
    let tagged := (rows.map (Prod.mk g)).filter (fun pair => keep pair.2)
    let sorted := tagged.mergeSort (fun a b => le a.2 b.2)
    (sorted.drop start).take size =
      (selectHere rows keep le start size).map (Prod.mk g) := by
  dsimp only [selectHere]
  rw [List.filter_map, List.map_take, List.map_drop]
  have sort_eq := List.map_mergeSort (l := rows.filter keep)
    (f := Prod.mk g) (r := le) (s := fun a b => le a.2 b.2)
    (fun _ _ _ _ => rfl)
  rw [sort_eq]
  rfl

/-- In particular every reported payload comes from that graph itself.
Enumerating names after a global LIMIT does not have this property. -/
theorem source_owns_row (visible : List Term) (rows : Term → List (Row Term Payload))
    (keep : Row Term Payload → Bool)
    (le : Row Term Payload → Row Term Payload → Bool)
    (start size : Nat) (g : Term) (p : Payload)
    (shown : (g, p) ∈ graph visible
      (fun h => selectHere (rows h) keep le start size)) :
    g ∈ visible ∧ ((none, p) ∈ rows g ∨ (some g, p) ∈ rows g) := by
  rw [← late_exact] at shown
  obtain ⟨visible_g, from_g⟩ := visible_only _ _ _ _ shown
  have original : ∀ r ∈ selectHere (rows g) keep le start size, r ∈ rows g := by
    intro r member
    have sorted := List.mem_of_mem_drop (List.mem_of_mem_take member)
    exact (List.mem_filter.mp (List.mem_mergeSort.mp sorted)).1
  exact ⟨visible_g, Or.imp (original _) (original _) from_g⟩

/-- In particular the empty input of a visible source still contributes
one ungrouped COUNT row. A missing source contributes none. -/
theorem count_all (visible : List Term) (rows : Term → List Payload) :
    late visible (fun g => [(none, (rows g).length)]) =
      visible.map (fun g => (g, (rows g).length)) := by
  rw [late_exact]
  induction visible with
  | nil => rfl
  | cons g rest ih =>
    simp only [graph, List.flatMap_cons, List.filterMap_cons, bindName,
      List.filterMap_nil, List.cons_append, List.nil_append, List.map_cons] at *
    exact congrArg (List.cons (g, (rows g).length)) ih

/-- MINUS tests for a shared bound variable and compatibility. An active
graph name is not a variable in either input mapping. -/
def minus {V R : Type} [DecidableEq V] (domain : R → List V)
    (agree : R → R → Bool) (left right : List R) :=
  left.filter fun a => !(right.any fun b =>
    agree a b && (domain a).any fun v => (domain b).contains v)

theorem disjoint_minus {V R : Type} [DecidableEq V] (domain : R → List V)
    (agree : R → R → Bool) (left right : List R)
    (disjoint : ∀ a ∈ left, ∀ b ∈ right, ∀ v ∈ domain a, v ∉ domain b) :
    minus domain agree left right = left := by
  apply List.filter_eq_self.mpr
  intro a ha
  simp only [Bool.not_eq_true', Bool.eq_false_iff]
  intro hit
  obtain ⟨b, hb, qualified⟩ := List.any_eq_true.mp hit
  rw [Bool.and_eq_true] at qualified
  obtain ⟨v, hv, present⟩ := List.any_eq_true.mp qualified.2
  exact disjoint a ha b hb v hv (List.contains_iff_mem.mp present)

/-- A path with one fixed endpoint includes its own endpoint once for
both * and ?. The path engine supplies distinct non-self endpoints. -/
def withIdentity (x : Term) (targets : List Term) :=
  x :: targets.filter (fun t => decide (t ≠ x))

theorem path_membership (x y : Term) (targets : List Term) :
    y ∈ withIdentity x targets ↔ y = x ∨ y ∈ targets := by
  by_cases eq : y = x <;> simp [withIdentity, eq]

theorem path_unique (x : Term) (targets : List Term) (distinct : targets.Nodup) :
    (withIdentity x targets).Nodup := by
  rw [withIdentity, List.nodup_cons]
  exact ⟨by simp, distinct.filter _⟩

/-- The identity arm is joined to the same visible graph names as the
non-self arm. A missing graph never acquires a path. -/
theorem path_in_graph (x y g : Term) (visible : List Term)
    (targets : Term → List Term) :
    (g, y) ∈ visible.flatMap (fun h => (withIdentity x (targets h)).map (h, ·)) ↔
      g ∈ visible ∧ (y = x ∨ y ∈ targets g) := by
  rw [List.mem_flatMap, ← path_membership]
  constructor
  · rintro ⟨a, ha, h⟩
    obtain ⟨b, hb, e⟩ := List.mem_map.mp h
    change (a, b) = (g, y) at e
    cases e
    exact ⟨ha, hb⟩
  · rintro ⟨hv, hy⟩
    exact ⟨g, hv, List.mem_map.mpr ⟨y, hy, rfl⟩⟩

/-- An ungrouped aggregate in each GRAPH has exactly one input row
with an unbound marker when the group is empty. A bound marker adds
the same fresh binding to every real solution. -/
def padded (rows : List Payload) : List (Option Payload) :=
  if rows.isEmpty then [none] else rows.map some

def countMarker (input : List (Option Payload)) : Nat :=
  (input.filter Option.isSome).length

theorem marker_count (rows : List Payload) :
    countMarker (padded rows) = rows.length := by
  have h : ((rows.map some).filter Option.isSome) = rows.map some := by
    apply List.filter_eq_self.mpr
    intro x hx
    obtain ⟨_, _, rfl⟩ := List.mem_map.mp hx
    rfl
  by_cases e : rows = []
  · simp [e, padded, countMarker]
  · simp [padded, countMarker, h, e]

omit [DecidableEq Term] in
theorem marker_bound (rows : List Payload) (read : Payload → Option Term) :
    (padded rows).filterMap (·.bind read) = rows.filterMap read := by
  cases rows with
  | nil => simp [padded]
  | cons a tail =>
    change ((a :: tail).map some).filterMap (·.bind read) = _
    rw [List.filterMap_map]
    rfl

/-- Count one occurrence of each distinct solution, keeping the last. -/
def uniqueCount {α : Type} [DecidableEq α] : List α → Nat
  | [] => 0
  | a :: tail => uniqueCount tail + if a ∈ tail then 0 else 1

theorem distinct_mark [DecidableEq Payload] (rows : List Payload) :
    uniqueCount (rows.map some) = uniqueCount rows := by
  induction rows with
  | nil => rfl
  | cons a rest ih => simp [uniqueCount, ih]

theorem distinct_count [DecidableEq Payload] (rows : List Payload) :
    (if countMarker (padded rows) = 0 then 0 else uniqueCount (padded rows)) =
      uniqueCount rows := by
  rw [marker_count]
  by_cases e : rows = []
  · simp [e, uniqueCount]
  · simp [padded, e, distinct_mark]

#print axioms marker_count
#print axioms marker_bound
#print axioms distinct_mark
#print axioms distinct_count
#print axioms path_membership
#print axioms path_unique
#print axioms path_in_graph
#print axioms slice_exact
#print axioms scalar_carrier
#print axioms source_owns_row
#print axioms count_all
#print axioms disjoint_minus
#print axioms independent
#print axioms one_graph
#print axioms late_exact
#print axioms visible_only
#print axioms no_fallback
end Garden.GraphScope
