import Std

/-!
# SPARQL §13.2. Multiple default sources

A term may itself contain a triple term. Blank node identity in a merge is
the pair of source identity and original label. The implementation uses
fresh representatives for these pairs. We assume the store is a set per
graph, the logical view is stable for a scan, fresh representatives are
injective and distinct from unscoped names, and index membership is exact.
-/
namespace Garden.Merge

inductive Term (B A : Type) where
  | blank (b : B)
  | atom (a : A)
  | triple (s : Term B A) (p : A) (o : Term B A)
deriving DecidableEq

variable {B A G X : Type}

def scope (g : G) : Term B A → Term (G × B) A
  | .atom a => .atom a
  | .blank b => .blank (g, b)
  | .triple s p o => .triple (scope g s) p (scope g o)

def forget : Term (G × B) A → Term B A
  | .atom a => .atom a
  | .blank b => .blank b.2
  | .triple s p o => .triple (forget s) p (forget o)

def ground : Term B A → Prop
  | .atom _ => True
  | .blank _ => False
  | .triple s _ o => ground s ∧ ground o

theorem round_trip (g : G) (x : Term B A) : forget (scope g x) = x := by
  induction x with
  | atom | blank => rfl
  | triple s p o hs ho => simp [scope, forget, hs, ho]

theorem equal_scopes (g h : G) (x : Term B A) :
    scope g x = scope h x ↔ g = h ∨ ground x := by
  induction x with
  | atom | blank => simp [scope, ground]
  | triple s p o hs ho =>
    simp only [scope, Term.triple.injEq, hs, ho, ground]
    grind

/-- Only a ground term can be shared across different sources. A bound
variable can always be translated back to its original at the same source. -/
theorem scoped_key (g h : G) (x y : Term B A) :
    scope g x = scope h y ↔ x = y ∧ (g = h ∨ ground x) := by
  constructor
  · intro same
    have e : x = y := by
      simpa only [round_trip] using congrArg forget same
    subst y
    exact ⟨rfl, (equal_scopes g h x).mp same⟩
  · rintro ⟨rfl, h⟩
    exact (equal_scopes _ _ _).mpr h

variable [DecidableEq X]

/-- The first contributing graph emits a triple. 'prior' is logical
membership in the preceding sources, answered by index probes in Rust. -/
def scan (prior : List X) : List (List X) → List X
  | [] => []
  | xs :: xss => xs.filter (fun x => decide (x ∉ prior)) ++ scan (xs ++ prior) xss

theorem membership (x : X) (prior : List X) (sources : List (List X)) :
    x ∈ scan prior sources ↔ x ∈ sources.flatten ∧ x ∉ prior := by
  induction sources generalizing prior with
  | nil => simp [scan]
  | cons xs rest ih =>
    simp only [scan, List.mem_append, List.mem_filter, decide_eq_true_eq, ih, List.flatten_cons]
    grind

theorem unique (prior : List X) (sources : List (List X))
    (sets : ∀ xs ∈ sources, xs.Nodup) :
    (scan prior sources).Nodup := by
  induction sources generalizing prior with
  | nil => simp [scan]
  | cons xs rest ih =>
    rw [scan, List.nodup_append]
    refine ⟨(sets xs (by simp)).filter _, ih _ (fun ys h => sets ys (by simp [h])), ?_⟩
    rintro x hx y hy rfl
    have first := (List.mem_filter.mp hx).1
    have later := (membership _ _ _).mp hy
    exact later.2 (List.mem_append_left _ first)

/-- The merge is a set before evaluation. Projection afterwards may
introduce equal rows and retains their full multiplicity. -/
theorem multiplicity (x : X) (sources : List (List X))
    (sets : ∀ xs ∈ sources, xs.Nodup) :
    (scan [] sources).count x = if x ∈ sources.flatten then 1 else 0 := by
  rw [List.nodup_iff_count_eq_ite.mp (unique [] sources sets) x]
  simp [membership]

theorem projected_length (f : X → A) (sources : List (List X)) :
    ((scan [] sources).map f).length = (scan [] sources).length :=
  List.length_map f

/-- For one pattern in one snapshot, each input lists its ground matches.
Blank-bearing matches bypass both duplicate checks by scoped_key. While
there are at most two contributing sources, point probes inspect those
sources. With three or more we switch back to the full index. -/
def probes (prior : List X) (active : List (List X)) : List X :=
  if active.length ≤ 2 then active.flatten else prior

def extend (active : List (List X)) (xs fresh : List X) : List (List X) :=
  if fresh = [] then active else xs :: active

def sparse (prior : List X) (active : List (List X)) : List (List X) → List X
  | [] => []
  | xs :: xss =>
    let fresh := xs.filter fun x => decide (x ∉ probes prior active)
    fresh ++ sparse (xs ++ prior) (extend active xs fresh) xss

def covers (prior : List X) (active : List (List X)) : Prop :=
  ∀ x, x ∈ active.flatten ↔ x ∈ prior

omit [DecidableEq X] in
theorem exact_probes {prior : List X} {active : List (List X)}
    (h : covers prior active) (x : X) : x ∈ probes prior active ↔ x ∈ prior := by
  unfold probes
  split
  · exact h x
  · rfl

theorem extends_cover {prior : List X} {active : List (List X)}
    (h : covers prior active) (xs : List X) :
    covers (xs ++ prior) (extend active xs (xs.filter fun x => decide (x ∉ prior))) := by
  intro x
  unfold extend
  split
  · rename_i empty
    have sub : x ∈ xs → x ∈ prior := by
      intro hx
      by_cases absent : x ∈ prior
      · exact absent
      have member : x ∈ xs.filter (fun y => decide (y ∉ prior)) :=
        List.mem_filter.mpr ⟨hx, by simp [absent]⟩
      rw [empty] at member
      contradiction
    rw [h x, List.mem_append]
    exact ⟨Or.inr, fun m => m.elim sub id⟩
  · simp only [List.flatten_cons, List.mem_append, h x]

/-- The order of ground emissions is the same, even across the change
in probe strategy. The implementation tracks just two source indices
and the number of contributors. The lists below are specification data. -/
theorem same_stream {prior : List X} {active : List (List X)}
    (h : covers prior active) (sources : List (List X)) :
    sparse prior active sources = scan prior sources := by
  induction sources generalizing prior active with
  | nil => rfl
  | cons xs rest ih =>
    have equal : (fun x : X => decide (x ∉ probes prior active)) =
        fun x => decide (x ∉ prior) := by
      funext x
      simp only [exact_probes h x]
    simp only [sparse, scan, equal, ih (extends_cover h xs)]

theorem sparse_merge (sources : List (List X)) :
    sparse [] [] sources = scan [] sources :=
  same_stream (by intro x; simp) sources

theorem sparse_multiplicity (x : X) (sources : List (List X))
    (sets : ∀ xs ∈ sources, xs.Nodup) :
    (sparse [] [] sources).count x = if x ∈ sources.flatten then 1 else 0 := by
  rw [sparse_merge, multiplicity x sources sets]

/-- Across all scans of the same snapshot, only fixed-size fully IRI
triples are eligible. A witness records an actual full key and source
index. There is no replacement. Table capacity does not depend on the
number of scans, graphs or results. -/
structure Witnesses (K : Type) where
  used : Nat
  lookup : K → Option Nat

def remember (cap : Nat) (w : Witnesses X) (x : X) (i : Nat) : Witnesses X :=
  if w.used < cap ∧ w.lookup x = none then
    ⟨w.used + 1, fun k => if k = x then some i else w.lookup k⟩
  else w

def observed (cap : Nat) (history : List (X × Nat)) : Witnesses X :=
  history.foldl (fun w e => remember cap w e.1 e.2) ⟨0, fun _ => none⟩

omit [DecidableEq X] in
def correct (w : Witnesses X) (history : List (X × Nat)) : Prop :=
  ∀ x i, w.lookup x = some i → (x, i) ∈ history

omit [DecidableEq X] in
def all_seen (cap : Nat) (w : Witnesses X) (history : List (X × Nat)) : Prop :=
  w.used < cap → ∀ x i, (x, i) ∈ history → w.lookup x ≠ none

theorem remember_step (cap : Nat) (w : Witnesses X) (h : List (X × Nat)) (x : X) (i : Nat)
    (ok : correct w h) (full : all_seen cap w h) (fits : w.used ≤ cap) :
    let u := remember cap w x i
    correct u (h ++ [(x, i)]) ∧ all_seen cap u (h ++ [(x, i)]) ∧ u.used ≤ cap := by
  unfold remember
  split
  · rename_i can
    refine ⟨?_, ?_, Nat.succ_le_of_lt can.1⟩
    · intro k j hk
      by_cases same : k = x
      · subst k
        simp at hk
        simp [hk]
      · simp only [ite_eq_right same] at hk
        exact List.mem_append_left _ (ok _ _ hk)
    · intro _ k j mem
      by_cases same : k = x
      · simp [same]
      · simp only [ite_eq_right same]
        rcases List.mem_append.mp mem with prior | recent
        · exact full can.1 _ _ prior
        · simp [same] at recent
  · rename_i cannot
    refine ⟨?_, ?_, fits⟩
    · intro k j hk
      exact List.mem_append_left _ (ok _ _ hk)
    · intro free k j mem
      rcases List.mem_append.mp mem with prior | recent
      · exact full free _ _ prior
      · have same : k = x := congrArg Prod.fst (List.mem_singleton.mp recent)
        subst k
        exact fun miss => cannot ⟨free, miss⟩

theorem witness_invariant (cap : Nat) (history : List (X × Nat)) :
    correct (observed cap history) history ∧ all_seen cap (observed cap history) history ∧
    (observed cap history).used ≤ cap := by
  obtain ⟨h, rfl⟩ : ∃ h : List (X × Nat), history = h.reverse :=
    ⟨history.reverse, by simp⟩
  induction h with
  | nil => simp [observed, correct, all_seen]
  | cons e h ih =>
    obtain ⟨x, i⟩ := e
    rw [List.reverse_cons]
    simpa only [observed, List.foldl_append, List.foldl_cons, List.foldl_nil] using
      remember_step cap (observed cap h.reverse) h.reverse x i ih.1 ih.2.1 ih.2.2

omit [DecidableEq X] in
def shortcut (cap : Nat) (w : Witnesses X) (x : X) (i : Nat) (fallback : Prop) : Prop :=
  match w.lookup x with
  | some j => if j < i then True else fallback
  | none => if w.used < cap then False else fallback

/-- All earlier matching sources have been traversed for this pattern.
The history may include unrelated observations or another scan of the
same key at this, an earlier, or a later source. A same-source witness
alone must never suppress a row. -/
theorem shortcut_exact (cap : Nat) (history : List (X × Nat)) (x : X) (i : Nat)
    (contains : X → Nat → Prop)
    (real : ∀ k j, (k, j) ∈ history → contains k j)
    (visited : ∀ j, j < i → contains x j → (x, j) ∈ history) :
    let prior := ∃ j, j < i ∧ contains x j
    shortcut cap (observed cap history) x i prior ↔ prior := by
  obtain ⟨ok, full, _⟩ := witness_invariant cap history
  dsimp [shortcut]
  split
  · rename_i j found
    split
    · rename_i earlier
      exact ⟨fun _ => ⟨j, earlier, real x j (ok x j found)⟩, fun _ => trivial⟩
    · rfl
  · rename_i miss
    split
    · rename_i free
      constructor
      · exact False.elim
      · rintro ⟨j, earlier, present⟩
        exact full free x j (visited j earlier present) miss
    · rfl

#print axioms remember_step
#print axioms witness_invariant
#print axioms shortcut_exact
#print axioms exact_probes
#print axioms extends_cover
#print axioms same_stream
#print axioms sparse_merge
#print axioms sparse_multiplicity
#print axioms round_trip
#print axioms equal_scopes
#print axioms scoped_key
#print axioms membership
#print axioms unique
#print axioms multiplicity
#print axioms projected_length
end Garden.Merge
