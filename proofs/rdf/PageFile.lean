import Std

/-!
# Bounded, append-only files

A file is written by one owner at a time. The index offers a frame to
readers only after a complete append. Existing readers can still hold
an old span. A failed append retires the writer's file. Short reads,
invalid digests and failed decodes are misses (PageCache.lean).
-/

namespace Garden.PageFile

abbrev Bytes := List UInt8

def read (file : Bytes) (start size : Nat) := (file.drop start).take size

theorem appended (file bytes : Bytes) :
    read (file ++ bytes) file.length bytes.length = bytes := by
  simp [read]

theorem unaffected (file bytes : Bytes) (start size : Nat)
    (valid : start + size ≤ file.length) :
    read (file ++ bytes) start size = read file start size := by
  unfold read
  rw [List.drop_append_of_le_length (by omega : start ≤ file.length)]
  apply List.take_append_of_le_length
  simp only [List.length_drop]
  omega

/-- Includes detached descriptors and writers. The permit is held
until the last reader drops its reference. -/
theorem quota (files : List Nat) (count cap : Nat)
    (permits : files.length ≤ count) (bounded : ∀ n ∈ files, n ≤ cap) :
    files.sum ≤ count * cap := by
  have sized : files.sum ≤ files.length * cap := by
    clear permits
    induction files with
    | nil => simp
    | cons n ns ih =>
      have a := bounded n (by simp)
      have b := ih (fun m h => bounded m (List.mem_cons_of_mem _ h))
      simp only [List.sum_cons, List.length_cons, Nat.add_mul, Nat.one_mul]
      omega
  exact Nat.le_trans sized (Nat.mul_le_mul_right cap permits)

/- A true slot is a join or count. List order is newest first.
   Protect the first budget such slots, then evict the oldest other
   slot. The Rust deque stores slots in the opposite order. -/
def available (budget : Nat) (slots : List Bool) (age : Nat) : Prop :=
  age < slots.length ∧
    (slots[age]? = some false ∨ budget ≤ (slots.take age).count true)

def rest (budget : Nat) (high : Bool) := if high then budget - 1 else budget

def pick : Nat → List Bool → Option Nat
  | _, [] => none
  | k, high :: slots =>
    match pick (rest k high) slots with
    | some age => some (age + 1)
    | none => if high && k != 0 then none else some 0

theorem head (k : Nat) (high : Bool) (xs : List Bool) :
    available k (high :: xs) 0 ↔ ¬ (high && k != 0) = true := by
  cases high <;> simp [available]

theorem tail (k i : Nat) (high : Bool) (xs : List Bool) :
    available k (high :: xs) (i+1) ↔ available (rest k high) xs i := by
  cases high <;> simp [available, rest]

theorem oldest (slots : List Bool) (budget : Nat) :
    match pick budget slots with
    | none => ∀ i, ¬ available budget slots i
    | some n => available budget slots n ∧ ∀ i, available budget slots i → i ≤ n := by
  induction slots generalizing budget with
  | nil => simp [pick, available]
  | cons high xs ih =>
    specialize ih (rest budget high)
    cases h : pick (rest budget high) xs with
    | some n =>
      simp only [h] at ih
      simp only [pick, h]
      refine ⟨(tail ..).mpr ih.1, ?_⟩
      intro i a
      cases i with
      | zero => omega
      | succ j => exact Nat.succ_le_succ (ih.2 j ((tail ..).mp a))
    | none =>
      simp only [h] at ih
      by_cases p : (high && budget != 0) = true
      · simp only [pick, h, ite_eq_left p]
        intro i
        cases i with
        | zero => exact fun a => (head ..).mp a p
        | succ j => exact fun a => ih j ((tail ..).mp a)
      · simp only [pick, h, ite_eq_right p]
        refine ⟨(head ..).mpr p, ?_⟩
        intro i a
        cases i with
        | zero => exact Nat.le_refl 0
        | succ j => exact False.elim (ih j ((tail ..).mp a))

theorem room (slots : List Bool) (budget : Nat) (h : budget < slots.length) :
    ∃ age, pick budget slots = some age ∧ age < slots.length := by
  have spec := oldest slots budget
  cases p : pick budget slots with
  | some n =>
    simp only [p] at spec
    exact ⟨n, rfl, spec.1.1⟩
  | none =>
    simp only [p] at spec
    exfalso
    clear p
    induction slots generalizing budget with
    | nil => simp at h
    | cons high xs ih =>
      have guarded : (high && budget != 0) = true :=
        Classical.byContradiction (fun e => spec 0 ((head ..).mpr e))
      simp only [Bool.and_eq_true, bne_iff_ne] at guarded
      simp only [List.length_cons] at h
      have small : rest budget high < xs.length := by
        simp only [rest, guarded.1, ite_true]
        omega
      exact ih (rest budget high) small
        (fun i a => spec (i+1) ((tail ..).mpr a))

#print axioms appended
#print axioms unaffected
#print axioms quota
#print axioms head
#print axioms tail
#print axioms oldest
#print axioms room

end Garden.PageFile
