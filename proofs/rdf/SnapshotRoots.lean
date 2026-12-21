import Std

/-!
# Completeness of the local snapshot's top level

A writer can create or remove a root after the file gate reopens. A candidate
can lose a root on the way to disk. The unchanged branch compares to the
previous generation, which can also lack a newly captured root.

Assume that the independent, gated enumeration sees each profile entry,
that the process-local and empty-tree classifications are correct, and
that the destination reports the names present there. A staged directory
needs no further descent to decide whether to require it. Clean stores
can be absent from staging and present in the previous generation.

This models the root check, including both destinations. Byte integrity,
the filesystem, file classification and synchronization are outside it.
-/
namespace Garden.SnapshotRoots

inductive Kind where
  | excluded
  | file
  | directory (containsDurableFile : Bool)

variable {Name : Type} [DecidableEq Name]

def necessary : Kind → Bool
  | .excluded => false
  | .file => true
  | .directory hasFile => hasFile

def remember (staged : List Name) (entry : Name × Kind) : Bool :=
  match entry.2 with
  | .excluded => false
  | .file => true
  | .directory hasFile => staged.contains entry.1 || hasFile

def roots (cut : List (Name × Kind)) (staged : List Name) : List Name :=
  (cut.filter (remember staged)).map Prod.fst

def missing (need present : List Name) : List Name :=
  need.filter fun x => !(present.contains x)

theorem remember_all {entry : Name × Kind} (stage : List Name)
    (h : necessary entry.2 = true) : remember stage entry = true := by
  rcases entry with ⟨k, kind⟩
  cases kind <;> simp_all [remember, necessary]

theorem inventory {cut : List (Name × Kind)} {k : Name} {kind : Kind}
    (stage : List Name) (h : (k, kind) ∈ cut) (req : necessary kind = true) :
    k ∈ roots cut stage := by
  exact List.mem_map.mpr ⟨(k, kind), List.mem_filter.mpr ⟨h, remember_all stage req⟩, rfl⟩

theorem missing_iff {need present : List Name} {k : Name} :
    k ∈ missing need present ↔ k ∈ need ∧ k ∉ present := by
  simp [missing]

theorem accepted {cut : List (Name × Kind)} {stage dest : List Name}
    (ok : missing (roots cut stage) dest = []) {k : Name} {kind : Kind}
    (h : (k, kind) ∈ cut) (req : necessary kind = true) : k ∈ dest := by
  by_cases found : k ∈ dest
  · exact found
  · have lost : k ∈ missing (roots cut stage) dest :=
      missing_iff.mpr ⟨inventory stage h req, found⟩
    simp [ok] at lost

-- The clean store may be missing even from a correct staging tree.
theorem clean_store_cannot_vanish (k : Name) (stage dest : List Name)
    (cut : List (Name × Kind)) (h : (k, .directory true) ∈ cut) (lost : k ∉ dest) :
    k ∈ missing (roots cut stage) dest :=
  missing_iff.mpr ⟨inventory stage h rfl, lost⟩

-- A later writer can create a whole new ledger. Only the next capture
-- can require that new name. This holds for arbitrary staged contents.
theorem later_name_not_required {k : Name} {cut : List (Name × Kind)}
    (fresh : ∀ kind, (k, kind) ∉ cut) (stage dest : List Name) :
    k ∉ missing (roots cut stage) dest := by
  intro lost
  obtain ⟨⟨name, kind⟩, h, eq⟩ := List.mem_map.mp (missing_iff.mp lost).1
  change name = k at eq
  subst name
  exact fresh kind (List.mem_filter.mp h).1

-- Comparing to live names rejects a complete old cut after creation,
-- and accepts a damaged old cut after deletion.
theorem live_false_alarm :
    missing [1, 2] [1] = [2] ∧ missing [1] [1] = [] := by decide

theorem live_false_acceptance :
    missing [1] [1] = [] ∧
    missing (roots [(1, .file), (2, .directory true)] [1]) [1] = [2] := by decide

#print axioms remember_all
#print axioms inventory
#print axioms missing_iff
#print axioms accepted
#print axioms clean_store_cannot_vanish
#print axioms later_name_not_required
#print axioms live_false_alarm
#print axioms live_false_acceptance

end Garden.SnapshotRoots
