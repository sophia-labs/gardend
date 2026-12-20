import Std

/-!
# Disposable result pages

An entry is a *verified* decoding of an anonymous page. Failed integrity
checks cannot add entries to this model. The reference maps a complete key
to the page of its historical snapshot. Equal keys must name the same
snapshot, query semantics and row order. The Rust adapter enforces this
using the store generation, RocksDB sequence and ingest counter, exact query bytes, a
process-fixed plan, and a bypass for public or restricted callers.
-/

namespace Garden.PageCache

inductive Scope | full | publicView deriving DecidableEq

structure Snapshot where
  garden : String
  incarnation : Nat
  generation : Nat
  sequenceNumber : Nat
  ingests : Nat
  scope : Scope
deriving DecidableEq

structure Key where
  snapshot : Snapshot
  query : String
  offset : Nat
  limit : Nat
  media : Option String
deriving DecidableEq

variable {Row : Type}

structure Page (Row : Type) where
  variables : List String
  bindings : List Row
  truncated : Bool

abbrev Cache (Row : Type) := List (Key × Page Row)

def hit (k : Key) (c : Cache Row) : Option (Page Row) :=
  if k.snapshot.scope = .full then
    (c.find? (fun e => decide (e.1 = k))).map Prod.snd
  else none

def Faithful (reference : Key → Page Row) (c : Cache Row) : Prop :=
  ∀ e ∈ c, e.1.snapshot.scope = .full ∧ e.2 = reference e.1

/-- Retirement includes eviction, I/O failure, corruption and restart.
Any ordering and any subset are permitted, including an empty cache. -/
inductive Transition (reference : Key → Page Row) : Cache Row → Cache Row → Prop
  | retire (a b) (subset : ∀ e ∈ b, e ∈ a) : Transition reference a b
  | save (a) (k : Key) (ok : k.snapshot.scope = .full) (n : Nat) :
      Transition reference a (((k, reference k) :: a).take n)

variable {f : Key → Page Row} {c d : Cache Row}

theorem preserve (ok : Faithful f c) (t : Transition f c d) : Faithful f d := by
  cases t with
  | retire b subset => exact fun e he => ok e (subset e he)
  | save k scope n =>
    intro e he
    rcases List.mem_cons.mp (List.mem_of_mem_take he) with eq | old
    · subst e
      exact ⟨scope, rfl⟩
    · exact ok e old

/-- Arbitrarily many replacements and losses preserve the invariant. -/
inductive Reached (ref : Key → Page Row) : Cache Row → Prop
  | empty : Reached ref []
  | step (a b) : Reached ref a → Transition ref a b → Reached ref b

theorem reachable_faithful (h : Reached f c) : Faithful f c := by
  induction h with
  | empty => simp [Faithful]
  | step _ _ _ t ih => exact preserve ih t

theorem exact_hit (k : Key) (p : Page Row) (e : hit k c = some p) :
    k.snapshot.scope = .full ∧ (k,p) ∈ c := by
  unfold hit at e
  split at e
  next scope =>
    refine ⟨scope, ?_⟩
    obtain ⟨⟨ticket, answer⟩, found, eq⟩ := Option.map_eq_some_iff.mp e
    have mem := List.mem_of_find?_eq_some found
    have yes := List.find?_some found
    change decide (ticket = k) = true at yes
    have same := of_decide_eq_true yes
    change answer = p at eq
    exact same ▸ eq ▸ mem
  next => contradiction

/-- A return, including a concurrent read of a retired file, is sound
for the requested snapshot. -/
theorem correct (h : Reached f c) (k : Key) :
    (hit k c).getD (f k) = f k := by
  cases eq : hit k c with
  | none => rfl
  | some p =>
    exact (reachable_faithful h _ (exact_hit k p eq).2).2

theorem no_public (k : Key) (h : k.snapshot.scope = .publicView) :
    hit k c = none := by simp [hit, h]

theorem cannot_resurrect (k : Key) (old : ∀ e ∈ c, e.1.snapshot ≠ k.snapshot) :
    hit k c = none := by
  cases h : hit k c with
  | none => rfl
  | some p => exact False.elim (old _ (exact_hit k p h).2 rfl)

/-- A native page uses none. A protocol frame uses the selected result
format. Even when the text, caller and data are unchanged, a frame from
one representation cannot satisfy a request for a different one. -/
theorem other_format (k : Key) (different : ∀ e ∈ c, e.1.media ≠ k.media) :
    hit k c = none := by
  cases h : hit k c with
  | none => rfl
  | some p => exact False.elim (different _ (exact_hit k p h).2 rfl)

#print axioms other_format
#print axioms preserve
#print axioms reachable_faithful
#print axioms exact_hit
#print axioms correct
#print axioms no_public
#print axioms cannot_resurrect
end Garden.PageCache
