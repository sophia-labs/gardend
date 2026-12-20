import Std

/-!
# DATA destinations

A row consists of its resolved name (none for the default graph) and
the triple it carries. The eligibility bit means the complete update is
one INSERT DATA or DELETE DATA operation. Prefix resolution, parser
correctness, the reserved name predicate and store execution are outside
this model. We verify routing *between* resolution and execution.
-/

namespace Garden.GraphRouting

abbrev Row (G T : Type) := Option G × T
variable {G T : Type}

def route (eligible : Bool) (user : G) (data : List (Row G T)) :=
  if eligible && data.all (fun x => x.1.isNone)
  then data.map (fun x => (some user, x.2))
  else data

theorem mixed_unchanged (eligible : Bool) (user g : G)
    (t : T) (data : List (Row G T)) (explicit : (some g, t) ∈ data) :
    route eligible user data = data := by
  unfold route
  split
  next h =>
    have all := (Bool.and_eq_true _ _).mp h
    have bad := List.all_eq_true.mp all.2 (some g, t) explicit
    contradiction
  · rfl

theorem only_single_data (user : G) (data : List (Row G T)) :
    route false user data = data := by simp [route]

theorem preserves_triples (eligible : Bool) (user : G) (data : List (Row G T)) :
    (route eligible user data).map Prod.snd = data.map Prod.snd := by
  unfold route
  split <;> simp [Function.comp_def]

theorem idempotent (eligible : Bool) (user : G) (data : List (Row G T)) :
    route eligible user (route eligible user data) = route eligible user data := by
  cases data with
  | nil => simp [route]
  | cons x xs =>
    by_cases h : (eligible && (x :: xs).all (fun q => q.1.isNone)) = true
    · have named : (some user, x.2) ∈ route eligible user (x :: xs) := by
        rw [route, ite_eq_left h]
        simp
      exact mixed_unchanged _ _ _ _ _ named
    · have same : route eligible user (x :: xs) = x :: xs := by
        rw [route, ite_eq_right h]
      rw [same, same]

/-- Model checking the distinct resolved graph names, once per name.
Check the whole request before executing any part. -/
def destinations [DecidableEq G] (data : List (Row G T)) :=
  (data.filterMap Prod.fst).eraseDups

def admit [DecidableEq G] (reserved : G → Bool) (data : List (Row G T)) :=
  if (destinations data).any reserved then none else some data

theorem authorized_exactly [DecidableEq G] (reserved : G → Bool)
    (data : List (Row G T)) :
    admit reserved data = some data ↔
      ∀ g t, (some g, t) ∈ data → reserved g = false := by
  have names (g : G) : g ∈ destinations data ↔ ∃ t, (some g, t) ∈ data := by
    simp [destinations, List.mem_filterMap]
  have ok : admit reserved data = some data ↔ (destinations data).any reserved = false := by
    unfold admit
    cases (destinations data).any reserved <;> simp
  rw [ok, List.any_eq_false]
  constructor
  · intro h g t mem
    simpa using h g ((names g).mpr ⟨t, mem⟩)
  · intro h g mem
    obtain ⟨t, member⟩ := (names g).mp mem
    simpa using h g t member

#print axioms mixed_unchanged
#print axioms only_single_data
#print axioms preserves_triples
#print axioms idempotent
#print axioms authorized_exactly
end Garden.GraphRouting
