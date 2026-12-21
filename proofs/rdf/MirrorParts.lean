import Std

/-!
A source transfer can replace the body of a manifest member with an index
into a previous verified bundle. The authoritative reply still provides
each member's metadata, current inventory, order, receipts and conflicts.

The model assumes that a validated key binds one body at a particular
scope, lookup is stable over the request, the supplied header is authentic,
and the final store update is atomic. It does not implement authentication,
serialization, hashing, manifest validation or browser storage.
-/
namespace Garden.MirrorParts

structure Scope where
  actor : Nat
  owner : Nat
  graph : Nat
  generation : Nat
  lifetime : Nat
deriving DecidableEq

structure Key where
  scope : Scope
  kind : Nat
  name : Nat
  incarnation : Nat
  digest : Nat
deriving DecidableEq

structure Entry where
  key : Key
  header : Nat
  body : List Nat
deriving DecidableEq

inductive Wire where
  | full (v : Entry)
  | reuse (i : Nat) (key : Key) (header : Nat)

abbrev Prior := Nat → Option Entry
abbrev Offer := Key → Option Nat

def emit (offer : Offer) (row : Entry) : Wire :=
  match offer row.key with
  | none => .full row
  | some i => .reuse i row.key row.header

def unpack (prior : Prior) : Wire → Option Entry
  | .full row => some row
  | .reuse i key h =>
    match prior i with
    | none => none
    | some p => if p.key = key then some ⟨key, h, p.body⟩ else none

def unpackAll (prior : Prior) : List Wire → Option (List Entry)
  | [] => some []
  | w :: ws =>
    match unpack prior w, unpackAll prior ws with
    | some p, some ps => some (p :: ps)
    | _, _ => none

def Accurate (prior : Prior) (offer : Offer) : Prop :=
  ∀ key i, offer key = some i → ∃ p, prior i = some p ∧ p.key = key

def Bound (prior : Prior) (rows : List Entry) : Prop :=
  ∀ r ∈ rows, ∀ i p, prior i = some p → p.key = r.key → p.body = r.body

theorem no_offer (row : Entry) (prior : Prior) :
    unpack prior (emit (fun _ => none) row) = some row := rfl

theorem one (prior : Prior) (offer : Offer) (row : Entry)
    (ha : Accurate prior offer) (hb : Bound prior [row]) :
    unpack prior (emit offer row) = some row := by
  cases picked : offer row.key with
  | none => simp [emit, picked, unpack]
  | some i =>
    obtain ⟨p, hp, hk⟩ := ha _ _ picked
    have he := hb row (by simp) i p hp hk
    simp [emit, picked, unpack, hp, hk, he]

-- The input list can contain insertions, deletions and arbitrary permutations.
-- The assertion is equality of the list, including the order and repetitions.
theorem round_trip (prior : Prior) (offer : Offer) (rows : List Entry)
    (ha : Accurate prior offer) (hb : Bound prior rows) :
    unpackAll prior (rows.map (emit offer)) = some rows := by
  induction rows with
  | nil => rfl
  | cons r rs ih =>
    have b1 : Bound prior [r] := by
      intro x hx
      apply hb x
      simp only [List.mem_singleton] at hx
      simp [hx]
    have b2 : Bound prior rs := by
      intro x hx
      exact hb x (List.mem_cons_of_mem r hx)
    simp [unpackAll, one _ _ _ ha b1, ih b2]

theorem missing (prior : Prior) (i : Nat) (key : Key) (h : Nat)
    (absent : prior i = none) :
    unpack prior (.reuse i key h) = none := by simp [unpack, absent]

theorem mismatch (prior : Prior) (i : Nat) (key : Key) (h : Nat) (p : Entry)
    (hp : prior i = some p) (different : p.key ≠ key) :
    unpack prior (.reuse i key h) = none := by simp [unpack, hp, different]

theorem changed_scope (prior : Prior) (i : Nat) (key : Key) (h : Nat) (p : Entry)
    (hp : prior i = some p) (different : p.key.scope ≠ key.scope) :
    unpack prior (.reuse i key h) = none :=
  mismatch prior i key h p hp (fun hk => different (congrArg Key.scope hk))

theorem replaced_document (prior : Prior) (i : Nat) (key : Key) (h : Nat) (p : Entry)
    (hp : prior i = some p) (different : p.key.incarnation ≠ key.incarnation) :
    unpack prior (.reuse i key h) = none :=
  mismatch prior i key h p hp (fun hk => different (congrArg Key.incarnation hk))

theorem direct_edit (prior : Prior) (i : Nat) (key : Key) (h : Nat) (p : Entry)
    (hp : prior i = some p) (different : p.key.digest ≠ key.digest) :
    unpack prior (.reuse i key h) = none :=
  mismatch prior i key h p hp (fun hk => different (congrArg Key.digest hk))

theorem header_always_fresh (prior : Prior) (i : Nat) (key : Key) (h : Nat)
    (p : Entry) (ok : unpack prior (.reuse i key h) = some p) :
    p.header = h ∧ p.key = key := by
  cases hit : prior i with
  | none => simp [unpack, hit] at ok
  | some old =>
    by_cases he : old.key = key
    · simp [unpack, hit, he] at ok
      rw [← ok]
      exact ⟨rfl,rfl⟩
    · simp [unpack, hit, he] at ok

theorem whole_or_nothing (prior : Prior) (ws : List Wire) (bad : Wire)
    (there : bad ∈ ws) (fails : unpack prior bad = none) :
    unpackAll prior ws = none := by
  induction ws with
  | nil => simp at there
  | cons w rest ih =>
    rcases List.mem_cons.mp there with first | later
    · subst w
      simp [unpackAll, fails]
    · cases hw : unpack prior w <;> simp [unpackAll, hw, ih later]

structure Current where
  revision : Nat
  receipts : List Nat
  conflicts : List Nat
  rows : List Entry
deriving DecidableEq

def commit (before reply : Current) (granted verified persisted : Bool)
    (resolved : Option (List Entry)) : Current :=
  if granted && verified && persisted then
    match resolved with
    | some rows => { reply with rows }
    | none => before
  else before

theorem publication (before reply : Current) (prior : Prior) (offer : Offer)
    (ha : Accurate prior offer) (hb : Bound prior reply.rows) :
    commit before reply true true true (unpackAll prior (reply.rows.map (emit offer))) = reply := by
  rw [round_trip prior offer reply.rows ha hb]
  rfl

theorem revoked (before reply : Current) (verified persisted : Bool) (r : Option (List Entry)) :
    commit before reply false verified persisted r = before := rfl

theorem bad_manifest (before reply : Current) (granted persisted : Bool) (r : Option (List Entry)) :
    commit before reply granted false persisted r = before := by cases granted <;> rfl

theorem quota_failure (before reply : Current) (granted verified : Bool) (r : Option (List Entry)) :
    commit before reply granted verified false r = before := by
  cases granted <;> cases verified <;> rfl

theorem no_partial_commit (before reply : Current) (g v p : Bool) :
    commit before reply g v p none = before := by
  cases g <;> cases v <;> cases p <;> rfl

#print axioms no_offer
#print axioms one
#print axioms round_trip
#print axioms missing
#print axioms mismatch
#print axioms changed_scope
#print axioms replaced_document
#print axioms direct_edit
#print axioms header_always_fresh
#print axioms whole_or_nothing
#print axioms publication
#print axioms revoked
#print axioms bad_manifest
#print axioms quota_failure
#print axioms no_partial_commit
end Garden.MirrorParts
