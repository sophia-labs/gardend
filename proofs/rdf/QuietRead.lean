import Std

/-!
Sleep after a read. The alternatives in this model are the ordinary
checkpoint decision and reuse of a previously committed object.

Assumptions. A successful hydrate installs the checked base. The epoch
lock totally orders completion signals. An auxiliary transaction can
change arbitrary plain files, but cannot mutate or replace a store.
Store writes register before the checkpoint can cover them. The caller
also checks identity, the binding, the base and the plain-file manifest.
Poison and overflow reject reuse. A decoded complete replay covers every
sequence above the starting watermark, and a batch with a non-marker
contributes at least one byte to the measure of effects. Incomplete
replays, missing base proofs and raw resume points cannot certify reuse.

A proof over the abstract decision and histories. Rust, lock acquisition,
RocksDB, file classification, and the journal decoder are outside Lean.
-/
namespace Garden.QuietRead

inductive Scope where
  | files
  | profile
  deriving DecidableEq, Repr

open Scope

def widen : Scope → Scope → Scope
  | files, files => files
  | _, _ => profile

theorem nested (x y : Scope) : widen x y = files ↔ x = files ∧ y = files := by
  cases x <;> cases y <;> simp [widen]

theorem order (x y : Scope) : widen x y = widen y x := by
  cases x <;> cases y <;> rfl

def combined : List Scope → Scope
  | [] => files
  | x :: xs => widen x (combined xs)

theorem ordinary_dominates (xs : List Scope) :
    combined xs = files ↔ profile ∉ xs := by
  induction xs with
  | nil => simp [combined]
  | cons x xs ih => cases x <;> simp [combined, nested, ih]

/-- The capture proof can follow an adjacent epoch only. -/
def carry (stamp next : Nat) : Nat :=
  if stamp + 1 = next then next else stamp

structure Epoch where
  now : Nat
  clean : Nat

def advance (s : Epoch) : Scope → Epoch
  | files => ⟨s.now + 1, carry s.clean (s.now + 1)⟩
  | profile => ⟨s.now + 1, s.clean⟩

def run (s : Epoch) (xs : List Scope) := xs.foldl advance s

theorem one_step (s : Epoch) (x : Scope) (ok : s.clean ≤ s.now) :
    (advance s x).clean = (advance s x).now ↔ s.clean = s.now ∧ x = files := by
  cases x with
  | files => simp only [advance, carry]; split <;> simp_all <;> omega
  | profile => simp only [advance]; simp; omega

theorem monotone (s : Epoch) (x : Scope) (ok : s.clean ≤ s.now) :
    (advance s x).clean ≤ (advance s x).now := by
  cases x with
  | files => simp only [advance, carry]; split <;> omega
  | profile => simp only [advance]; omega

theorem unbroken (s : Epoch) (xs : List Scope) (ok : s.clean ≤ s.now) :
    (run s xs).clean = (run s xs).now ↔ s.clean = s.now ∧ profile ∉ xs := by
  induction xs generalizing s with
  | nil => simp [run]
  | cons x xs ih =>
    change (run (advance s x) xs).clean = (run (advance s x) xs).now ↔ _
    rw [ih _ (monotone s x ok), one_step s x ok]
    cases x <;> simp

theorem never_revives (s : Epoch) (xs : List Scope) (stale : s.clean < s.now) :
    (run s xs).clean ≠ (run s xs).now := by
  rw [Ne, unbroken s xs (Nat.le_of_lt stale)]
  exact fun h => (Nat.ne_of_lt stale) h.1

/-- The auxiliary store operation is the identity on RDF. Profile writes
    can change it arbitrarily. All plain files are checked separately. -/
def applyWrites {α : Type} (f : α → α) (a : α) : List Scope → α
  | [] => a
  | files :: xs => applyWrites f a xs
  | profile :: xs => applyWrites f (f a) xs

theorem store_reuse {α : Type} (f : α → α) (a : α) (s : Epoch)
    (xs : List Scope) (ok : s.clean ≤ s.now)
    (useSeed : (run s xs).clean = (run s xs).now) :
    applyWrites f a xs = a := by
  have only := ((unbroken s xs ok).mp useSeed).2
  clear useSeed
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | files => exact ih (by simpa using only)
    | profile => simp at only

/-- A batch is abstracted to its action and contribution to effect
    bytes. Even an idempotent delete contributes a positive amount. -/
inductive Batch (α : Type) where
  | markers
  | data (extra : Nat) (f : α → α)

variable {α : Type}

def bytes : List (Batch α) → Nat
  | [] => 0
  | .markers :: xs => bytes xs
  | .data n _ :: xs => (n + 1) + bytes xs

def applyLog (a : α) : List (Batch α) → α
  | [] => a
  | .markers :: xs => applyLog a xs
  | .data _ f :: xs => applyLog (f a) xs

theorem marker_identity (a : α) (xs : List (Batch α)) (empty : bytes xs = 0) :
    applyLog a xs = a := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | markers => exact ih empty
    | data n f => simp only [bytes] at empty; omega

theorem real_record_forces_claim (pre post : List (Batch α))
    (n : Nat) (f : α → α) : 0 < bytes (pre ++ .data n f :: post) := by
  induction pre with
  | nil => simp only [List.nil_append, bytes]; omega
  | cons x xs ih => cases x <;> simp only [List.cons_append, bytes] <;> omega

structure Cursor where
  head : Nat
  floor : Nat
  effect : Nat

def resume (head floor after : Nat) (certified : Bool) : Cursor :=
  ⟨head, floor, if certified then after else head⟩

def append (c : Cursor) (isData : Bool) : Cursor :=
  ⟨c.head + 1, c.floor, if isData then c.head + 1 else c.effect⟩

theorem head_floor (head floor after : Nat) (b : Bool) :
    (resume head floor after b).head = head ∧
    (resume head floor after b).floor = floor := ⟨rfl,rfl⟩

theorem later_write (head floor after : Nat) (b : Bool) (valid : after ≤ head) :
    after < (append (resume head floor after b) true).effect := by
  change after < head + 1
  omega

theorem markers_never_hide_data (c : Cursor) (xs : List Bool) (h : c.effect ≤ c.head) :
    c.effect ≤ (xs.foldl append c).effect := by
  induction xs generalizing c with
  | nil => exact Nat.le_refl _
  | cons x xs ih =>
    change c.effect ≤ (xs.foldl append (append c x)).effect
    have ok : (append c x).effect ≤ (append c x).head := by cases x <;> simp [append] <;> omega
    apply Nat.le_trans _ (ih _ ok)
    cases x <;> simp [append] <;> omega

theorem reuse_safe (graph : α) (f : α → α) (base : Epoch) (good : base.clean ≤ base.now)
    (events : List Scope) (tail : List (Batch α))
    (stable : (run base events).clean = (run base events).now)
    (markers : bytes tail = 0) :
    applyWrites f (applyLog graph tail) events = graph := by
  rw [marker_identity graph tail markers, store_reuse f graph base events good stable]

#print axioms nested
#print axioms order
#print axioms ordinary_dominates
#print axioms one_step
#print axioms monotone
#print axioms unbroken
#print axioms never_revives
#print axioms store_reuse
#print axioms marker_identity
#print axioms real_record_forces_claim
#print axioms head_floor
#print axioms later_write
#print axioms markers_never_hide_data
#print axioms reuse_safe
end Garden.QuietRead
