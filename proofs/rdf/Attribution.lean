import Std

/-!
# An additional property on a statement description

A key is the exact (named graph, report term, attribute predicate). The
remaining bindings of the report, local assertions, and any additional
graphs asserting its triple are supplied in 'rows'. The new variable is
fresh. No other binding depends on its value. Project can hide any columns.
Assume that the snapshot lookup enumerates exactly the objects for this key.
The reference algebra takes every description with each matching object.
The implementation iterates objects first for bounded retained space. The
two orders are equal as bags, even for identical projected solutions.
-/

namespace Garden.Attribution
open List

variable {A B V K : Type}

theorem pull (xs : List B) (h : B → V) (tail : B → List V) :
    Perm (xs.flatMap fun b => h b :: tail b) (xs.map h ++ xs.flatMap tail) := by
  induction xs with
  | nil => exact Perm.refl _
  | cons b rest ih =>
    simp only [flatMap_cons, map_cons, cons_append]
    apply Perm.cons
    refine (Perm.append_left _ ih).trans ?_
    rw [← List.append_assoc, ← List.append_assoc]
    exact Perm.append_right _ perm_append_comm

theorem swap (attr : List A) (rows : List B) (project : A → B → V) :
    Perm (attr.flatMap fun a => rows.map (project a))
         (rows.flatMap fun b => attr.map (fun a => project a b)) := by
  induction attr with
  | nil => simp
  | cons a rest ih =>
    simp only [flatMap_cons, map_cons]
    exact (Perm.append_left _ ih).trans
      (pull rows (project a) (fun b => rest.map fun a => project a b)).symm

variable [DecidableEq K]

def objects (data : List (K × A)) (k : K) :=
  data.filterMap fun p => if p.1 = k then some p.2 else none

def scan (index : K → List A) (rows : K → List B) (project : K → A → B → V)
    (keys : List K) :=
  keys.flatMap fun k => (index k).flatMap fun a => (rows k).map (project k a)

def join (data : List (K × A)) (rows : K → List B) (project : K → A → B → V)
    (keys : List K) :=
  keys.flatMap fun k =>
    (rows k).flatMap fun b => (objects data k).map fun a => project k a b

theorem same_bag (data : List (K × A)) (index : K → List A) (rows : K → List B)
    (project : K → A → B → V) (keys : List K)
    (exactLookup : ∀ k, index k = objects data k) :
    Perm (scan index rows project keys) (join data rows project keys) := by
  induction keys with
  | nil => exact Perm.refl _
  | cons k rest ih =>
    simp only [scan, join, flatMap_cons, exactLookup] at ih ⊢
    exact Perm.append (swap _ _ _) ih

theorem unrelated (data : List (K × A)) (k other : K) (val : A)
    (different : other ≠ k) :
    objects ((other, val) :: data) k = objects data k := by
  simp [objects, different]

theorem cardinality (attr : List A) (rows : List B) (project : A → B → V) :
    (attr.flatMap fun a => rows.map (project a)).length = attr.length * rows.length := by
  induction attr with
  | nil => simp
  | cons a rest ih => simp [ih, Nat.add_mul, Nat.add_comm]

#print axioms pull
#print axioms swap
#print axioms same_bag
#print axioms unrelated
#print axioms cardinality
end Garden.Attribution
