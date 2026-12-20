import Std

/-!
# Did the cited graph assert this triple?

The named part of an RDF dataset is a set of (triple, name) pairs. A
citation supplies one name, or none for a literal or a triple term.
Different reports can make the same citation, and a report can carry
several citation rows. Only the dataset, never the reports, is unique.
A constant graph is obtained by supplying the same name for each row.
-/
namespace Garden.Citation

variable {T G R V : Type} [DecidableEq T] [DecidableEq G]

theorem singleton_probe {A : Type} [DecidableEq A] (xs : List A) (unique : xs.Nodup) (x : A) :
    xs.filter (fun y => decide (y = x)) = (if x ∈ xs then [x] else []) := by
  induction xs with
  | nil => simp
  | cons y rest ih =>
    obtain ⟨absent, tail⟩ := List.nodup_cons.mp unique
    by_cases h : y = x
    · subst y
      simp [ih tail, absent]
    · simp [ih tail, h, Ne.symm h]

def joinRow (data : List (T × G)) (named : G → Bool)
    (triple : R → T) (cite : R → Option G) (r : R) : List (R × G) :=
  match cite r with
  | none => []
  | some g =>
    if named g then
      (data.filter (fun q => decide (q = (triple r, g)))).map fun q => (r, q.2)
    else []

def readRow (has : T → G → Bool) (named : G → Bool)
    (triple : R → T) (cite : R → Option G) (r : R) : List (R × G) :=
  match cite r with
  | none => []
  | some g => if named g && has (triple r) g then [(r,g)] else []

theorem row_exact (data : List (T × G)) (unique : data.Nodup)
    (has : T → G → Bool) (exact : ∀ t g, has t g = decide ((t,g) ∈ data))
    (named : G → Bool) (triple : R → T) (cite : R → Option G) (r : R) :
    readRow has named triple cite r = joinRow data named triple cite r := by
  unfold readRow joinRow
  cases cite r with
  | none => rfl
  | some g =>
    simp only [singleton_probe data unique, exact]
    cases named g <;> by_cases h : (triple r, g) ∈ data <;> simp [h]

theorem answers (data : List (T × G)) (unique : data.Nodup)
    (has : T → G → Bool) (exact : ∀ t g, has t g = decide ((t,g) ∈ data))
    (named : G → Bool) (triple : R → T) (cite : R → Option G)
    (reports : List R) (project : R × G → V) :
    (reports.flatMap (readRow has named triple cite)).map project =
      (reports.flatMap (joinRow data named triple cite)).map project := by
  rw [funext (row_exact data unique has exact named triple cite)]

theorem uncited_no_effect (has : T → G → Bool) (named : G → Bool)
    (triple : R → T) (cite : R → Option G) (r : R) (t : T) (g : G)
    (uncited : cite r ≠ some g) :
    readRow (fun x y => has x y || decide ((x,y) = (t,g))) named triple cite r =
      readRow has named triple cite r := by
  unfold readRow
  cases h : cite r with
  | none => rfl
  | some b =>
    have ne : b ≠ g := by
      intro eq
      exact uncited (eq ▸ h)
    simp [ne]

#print axioms singleton_probe
#print axioms row_exact
#print axioms answers
#print axioms uncited_no_effect
end Garden.Citation
