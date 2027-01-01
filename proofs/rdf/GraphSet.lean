import Std

/-!
# Selected named graphs at one revision

A range read returns all its N-Triples, including an empty byte string
for either a missing name or an empty graph. The reader never infers
graph existence. Version equality means the same store, write generation,
commit and ingest count. A validator here is an abstract identifier for
an exact ordered answer. The implementation uses a content digest. These
physical and representation assumptions are not proved by this model.
-/

namespace Garden.GraphSet

abbrev Name := Nat
abbrev NT := List UInt8
abbrev Snapshot := Name → NT
abbrev Reply := List (Name × NT)

def select (s : Snapshot) (qs : List Name) : Reply :=
  qs.map fun n => (n, s n)

theorem in_order (s : Snapshot) (qs : List Name) :
    (select s qs).map Prod.fst = qs := by
  simp [select, Function.comp_def]

theorem same_snapshot (s : Snapshot) (qs : List Name) (n : Name) (b : NT) :
    (n, b) ∈ select s qs ↔ n ∈ qs ∧ b = s n := by
  simp [select, eq_comm]
  constructor
  · rintro ⟨a, ha, rfl, hb⟩
    exact ⟨ha, hb⟩
  · rintro ⟨hn, hb⟩
    exact ⟨n, hn, rfl, hb⟩

theorem locality (s t : Snapshot) (qs : List Name) (h : ∀ n ∈ qs, s n = t n) :
    select s qs = select t qs := by
  apply List.map_congr_left
  intro n hn
  rw [h n hn]

theorem member_change (s t : Snapshot) (qs : List Name) (n : Name) (inQ : n ∈ qs)
    (diff : s n ≠ t n) : select s qs ≠ select t qs := by
  intro same
  have h := (same_snapshot s qs n (s n)).mpr ⟨inQ, rfl⟩
  rw [same] at h
  exact diff ((same_snapshot t qs n (s n)).mp h).2

def bytes : Reply → Nat
  | [] => 0
  | (_, data) :: tail => data.length + bytes tail

-- One budget spans all members. No prefix can escape on an overrun.
def fill (budget : Nat) : Reply → Option Reply
  | [] => some []
  | (n, data) :: tail =>
    if data.length ≤ budget then
      (fill (budget - data.length) tail).map (fun rest => (n, data) :: rest)
    else none

theorem bounded (r : Reply) (k : Nat) :
    fill k r = if bytes r ≤ k then some r else none := by
  induction r generalizing k with
  | nil => simp [fill, bytes]
  | cons pair r ih =>
    obtain ⟨n, data⟩ := pair
    by_cases fits : data.length ≤ k
    · have h : bytes r ≤ k - data.length ↔ data.length + bytes r ≤ k := by omega
      by_cases part : data.length + bytes r ≤ k
      · simp [fill, bytes, fits, ih, h, part]
      · simp [fill, bytes, fits, ih, h, part]
    · have no : ¬ data.length + bytes r ≤ k := by omega
      simp [fill, bytes, fits, no]

theorem no_partial (r a : Reply) (k : Nat) (h : fill k r = some a) :
    a = r ∧ bytes a ≤ k := by
  rw [bounded] at h
  split at h
  · cases h
    exact ⟨rfl, by assumption⟩
  · contradiction

theorem reorder_misses (s t : Snapshot) (p q : List Name) (diff : p ≠ q) :
    select s p ≠ select t q := by
  intro same
  exact diff (by rw [← in_order s p, same, in_order])

structure Version where
  incarnation : Nat
  writes : Nat
  sequenceNumber : Nat
  ingests : Nat
  deriving DecidableEq

structure Stamp where
  ver : Version
  workspace : Nat
  names : List Name
  content : Reply

def valid (read : Version → Snapshot) (st : Stamp) : Prop :=
  st.content = select (read st.ver) st.names

def hit (st : Stamp) (v : Version) (w : Nat) (qs : List Name) (tag : Reply)
    (admitted : Bool) : Prop :=
  admitted = true ∧ st.ver = v ∧ st.workspace = w ∧ st.names = qs ∧ tag = st.content

theorem verified_hit (read : Version → Snapshot) (st : Stamp)
    (v : Version) (w : Nat) (qs : List Name) (tag : Reply) (p : Bool)
    (good : valid read st) (ok : hit st v w qs tag p) :
    p = true ∧ tag = select (read v) qs := by
  obtain ⟨auth, rfl, _, rfl, rfl⟩ := ok
  exact ⟨auth, good⟩

theorem no_reuse_after_ingest (st : Stamp)
    (v : Version) (w : Nat) (qs : List Name) (tag : Reply) (p : Bool)
    (moved : v.ingests ≠ st.ver.ingests) : ¬hit st v w qs tag p := by
  intro ok
  exact moved (congrArg Version.ingests ok.2.1.symm)

theorem no_reuse_after_reopen (st : Stamp)
    (v : Version) (w : Nat) (qs : List Name) (tag : Reply) (p : Bool)
    (moved : v.incarnation ≠ st.ver.incarnation) : ¬hit st v w qs tag p := by
  intro ok
  exact moved (congrArg Version.incarnation ok.2.1.symm)

theorem forbidden (st : Stamp) (v : Version) (w : Nat) (qs : List Name) (tag : Reply) :
    ¬hit st v w qs tag false := by simp [hit]

-- A refresh begun before a local write cannot satisfy a request to
-- observe that write if its selected member changed.
theorem no_lost_refresh (read : Version → Snapshot) (st : Stamp)
    (v : Version) (w : Nat) (qs : List Name) (tag : Reply) (p : Bool)
    (n : Name) (member : n ∈ qs) (good : valid read st)
    (changed : read st.ver n ≠ read v n) : ¬hit st v w qs tag p := by
  intro ok
  have same := (verified_hit read st v w qs tag p good ok).2
  have key := ok.2.2.2.1
  have tagEq := ok.2.2.2.2
  unfold valid at good
  rw [tagEq, good, key] at same
  exact member_change _ _ _ n member changed same

#print axioms in_order
#print axioms same_snapshot
#print axioms locality
#print axioms member_change
#print axioms bounded
#print axioms no_partial
#print axioms reorder_misses
#print axioms verified_hit
#print axioms no_reuse_after_ingest
#print axioms no_reuse_after_reopen
#print axioms forbidden
#print axioms no_lost_refresh
end Garden.GraphSet
