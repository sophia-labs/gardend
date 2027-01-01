import Std

/-!
# Partial checkpoint packs

The planner walks the selected slices in increasing start order. The
relation below stores the last item at the head of each list. 'start'
represents a new GET even if a merge would be possible. A byte cap, a
hole or ending the pack can therefore only prevent a merge. Each
'extend' must touch or overlap the last interval and start no further
left. The implementation checks pack identity, sizes and bounds first.

These laws concern range requests to one immutable pack. They assume
successful transport returning the specified bytes. Decoding, the
per-file hash checks and atomic installation are separate Rust checks.
-/

namespace Garden.PackRanges

structure Interval where
  lo : Nat
  hi : Nat

def atByte (x : Nat) (s : Interval) := s.lo ≤ x ∧ x < s.hi

def covered (x : Nat) (ss : List Interval) := ∃ s ∈ ss, atByte x s

def within (s outer : Interval) := outer.lo ≤ s.lo ∧ s.hi ≤ outer.hi

def joined (a b : Interval) : Interval := ⟨a.lo, max a.hi b.hi⟩

def size (ss : List Interval) := (ss.map fun s => s.hi - s.lo).sum

inductive Plan : List Interval → List Interval → Prop where
  | empty : Plan [] []
  | start {files reads} (s) (prev : Plan files reads) :
      Plan (s :: files) (s :: reads)
  | extend {files reads} (s a) (prev : Plan files (a :: reads))
      (sorted : a.lo ≤ s.lo) (touches : s.lo ≤ a.hi) :
      Plan (s :: files) (joined a s :: reads)

variable {files requests : List Interval}

theorem covered_cons (x) (s : Interval) (ss) :
    covered x (s :: ss) ↔ atByte x s ∨ covered x ss := by
  simp [covered, or_and_right, exists_or]

theorem same_bytes (p : Plan files requests) (x : Nat) :
    covered x requests ↔ covered x files := by
  induction p with
  | empty => rfl
  | start s prev ih => simp only [covered_cons, ih]
  | extend s a prev sorted touches ih =>
    rw [covered_cons] at ih
    rw [covered_cons, covered_cons, ← ih]
    have eq : atByte x (joined a s) ↔ atByte x s ∨ atByte x a := by
      simp only [atByte, joined]
      omega
    rw [eq, or_assoc]

theorem transport_bound (p : Plan files requests) :
    requests.length ≤ files.length ∧ size requests ≤ size files := by
  induction p with
  | empty => simp [size]
  | start s prev ih =>
    simp only [size, List.map_cons, List.sum_cons, List.length_cons] at *
    omega
  | extend s a prev sorted touches ih =>
    simp only [size, joined, List.map_cons, List.sum_cons, List.length_cons] at *
    omega

/-- Even if a later GET overlaps an earlier one, an individual member
never needs to be assembled from two responses. -/
theorem intact (p : Plan files requests) :
    ∀ s ∈ files, ∃ outer ∈ requests, within s outer := by
  induction p with
  | empty => simp
  | start s prev ih =>
    intro f h
    rcases List.mem_cons.mp h with rfl | other
    · exact ⟨f, List.mem_cons_self, Nat.le_refl _, Nat.le_refl _⟩
    · obtain ⟨outer, mem, sub⟩ := ih f other
      exact ⟨outer, List.mem_cons_of_mem _ mem, sub⟩
  | extend s a prev sorted touches ih =>
    intro f h
    rcases List.mem_cons.mp h with rfl | other
    · exact ⟨joined a f, List.mem_cons_self, sorted, Nat.le_max_right _ _⟩
    · obtain ⟨outer, mem, sub⟩ := ih f other
      rcases List.mem_cons.mp mem with rfl | old
      · exact ⟨joined outer s, List.mem_cons_self, sub.1, Nat.le_trans sub.2 (Nat.le_max_left _ _)⟩
      · exact ⟨outer, List.mem_cons_of_mem _ old, sub⟩

/-- Rebasing the selected slice for read_member_at is in bounds and
returns the same byte as an individual GET at every member offset. -/
theorem rebase (pack : Nat → UInt8) {s outer : Interval} (sub : within s outer)
    (i : Nat) (byte : i < s.hi - s.lo) :
    let index := s.lo - outer.lo + i
    index < outer.hi - outer.lo ∧ pack (outer.lo + index) = pack (s.lo + i) := by
  unfold within at sub
  dsimp
  constructor
  · omega
  · congr 1
    omega

#print axioms covered_cons
#print axioms same_bytes
#print axioms transport_bound
#print axioms intact
#print axioms rebase

end Garden.PackRanges
