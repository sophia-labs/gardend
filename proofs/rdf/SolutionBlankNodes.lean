import Std

/-!
  The state of a single SPARQL BNODE evaluation scope.
  A fresh allocation draws a name from an injective supply disjoint
  from the input dataset. Each solution has its own partial label map.
  The map is carried across expressions and never copied into another
  solution, even if their visible bindings coincide.

  A single increasing counter models the supply across solutions.
  The actual allocator uses the same random generator as BNODE().
  No claim is made about the generator or about physical randomness.
  Labels may be arbitrary strings. A name is never derived from a label.
-/
namespace Garden.SolutionBlankNodes

structure State where
  next : Nat
  labels : String → Option Nat

def valid (s : State) : Prop :=
  (∀ l k, s.labels l = some k → k < s.next) ∧
  (∀ l r k, s.labels l = some k → s.labels r = some k → l = r)

def start (k : Nat) : State := ⟨k, fun _ => none⟩

def mint (s : State) (l : String) : State :=
  ⟨s.next + 1, fun x => if x = l then some s.next else s.labels x⟩

def named (s : State) (l : String) : Nat × State :=
  match s.labels l with
  | none => (s.next, mint s l)
  | some k => (k, s)

def anonymous (s : State) : Nat × State := (s.next, { s with next := s.next + 1 })

theorem empty_valid (k : Nat) : valid (start k) := by
  simp [start, valid]

theorem mint_valid {s : State} (h : valid s) (l : String) : valid (mint s l) := by
  constructor
  · intro a k ha
    by_cases e : a = l
    · simp [mint, e] at ha
      simp [mint, ← ha]
    · simp [mint, e] at ha
      exact Nat.lt_succ_of_lt (h.1 _ _ ha)
  · intro a b k ha hb
    by_cases ae : a = l <;> by_cases be : b = l
    · exact ae.trans be.symm
    · simp [mint, ae] at ha
      simp [mint, be] at hb
      have := h.1 b k hb
      omega
    · simp [mint, ae] at ha
      simp [mint, be] at hb
      have := h.1 a k ha
      omega
    · simp [mint, ae] at ha
      simp [mint, be] at hb
      exact h.2 a b k ha hb

theorem named_valid {s : State} (h : valid s) (l : String) : valid (named s l).2 := by
  unfold named
  split
  · exact mint_valid h l
  · exact h

theorem remember (s : State) (l : String) :
    (named s l).2.labels l = some (named s l).1 := by
  cases he : s.labels l <;> simp [named, he, mint]

theorem keep_other (s : State) {a b : String} (ne : a ≠ b) :
    (named s b).2.labels a = s.labels a := by
  cases he : s.labels b <;> simp [named, he, mint, ne]

theorem repeated (s : State) (l : String) :
    named (named s l).2 l = named s l := by
  cases he : s.labels l <;> simp [named, he, mint]

theorem no_alias {s : State} (h : valid s) {a b : String} (ne : a ≠ b) :
    (named s a).1 ≠ (named (named s a).2 b).1 := by
  intro eq
  have ha := (keep_other (named s a).2 ne).trans (remember s a)
  rw [eq] at ha
  exact ne ((named_valid (named_valid h a) b).2 a b _ ha (remember (named s a).2 b))

theorem anonymous_valid {s : State} (h : valid s) : valid (anonymous s).2 := by
  exact ⟨fun a k ha => Nat.lt_succ_of_lt (h.1 a k ha), h.2⟩

theorem anonymous_distinct (s : State) :
    (anonymous s).1 ≠ (anonymous (anonymous s).2).1 := by
  simp [anonymous]

theorem new_scope {s : State} (h : valid s) {l : String} {k : Nat}
    (old : s.labels l = some k) (m : String) :
    k ≠ (named (start s.next) m).1 := by
  simpa [start, named] using Nat.ne_of_lt (h.1 _ _ old)

#print axioms empty_valid
#print axioms mint_valid
#print axioms named_valid
#print axioms remember
#print axioms keep_other
#print axioms repeated
#print axioms no_alias
#print axioms anonymous_valid
#print axioms anonymous_distinct
#print axioms new_scope

end Garden.SolutionBlankNodes
