import Std

/-!
# Empty graph names and progress of CLEAR

The GSPO range contains all and only the named quads of this transaction,
in a deterministic order. A successful batch removes precisely its prefix
from the next GSPO read. These are assumptions about the storage adapter.
A clear never deletes a name, so the size of the graph catalogue cannot
serve as a decreasing measure. The batch width is positive.
-/

namespace Garden.NamedClear

variable {G T R : Type}

structure Dataset (Graph Triple : Type) where
  names : List Graph
  named : List (Graph × Triple)
  unnamed : List Triple

def clear (all : Bool) (d : Dataset G T) : Dataset G T :=
  ⟨d.names, [], if all then [] else d.unnamed⟩

def remove (all : Bool) (d : Dataset G T) : Dataset G T :=
  { clear all d with names := [] }

theorem keeps_names (d : Dataset G T) (all : Bool) (g : G) :
    g ∈ (clear all d).names ↔ g ∈ d.names := Iff.rfl

theorem different_from_drop (d : Dataset G T) (all : Bool) (h : d.names ≠ []) :
    clear all d ≠ remove all d := by
  intro same
  exact h (congrArg Dataset.names same)

theorem stable_name_batch (d : Dataset G T) (width : Nat) (all : Bool)
    (h : width ≤ d.names.length) :
    (List.take width (clear all d).names).length = width := by
  simp [clear, List.length_take, Nat.min_eq_left h]

theorem progress (rows : List R) (width : Nat) (pos : 0 < width)
    (full : width ≤ rows.length) :
    (rows.drop width).length < rows.length := by
  rw [List.length_drop]
  omega

/-- Sequence of removal requests, including every final partial batch.
The exact multiple case ends on an empty batch. -/
def drain (width : Nat) (pos : 0 < width) (rows : List R) : List R :=
  if _full : width ≤ rows.length then
    rows.take width ++ drain width pos (rows.drop width)
  else
    rows.take width
termination_by rows.length
decreasing_by exact progress rows width pos _full

theorem drain_exact (width : Nat) (pos : 0 < width) (rows : List R) :
    drain width pos rows = rows := by
  rw [drain]
  split
  · rw [drain_exact width pos (rows.drop width), List.take_append_drop]
  · apply List.take_of_length_le
    omega
termination_by rows.length
decreasing_by apply progress _ _ pos; assumption

/-- Under the successful-removal hypothesis, the prefix length of the
issued removal requests determines how many rows have disappeared. -/
def readable (width : Nat) (pos : 0 < width) (all : Bool)
    (d : Dataset G T) : Dataset G T :=
  ⟨d.names, d.named.drop (drain width pos d.named).length,
    if all then d.unnamed.drop (drain width pos d.unnamed).length else d.unnamed⟩

theorem transaction_equivalence (width : Nat) (pos : 0 < width) (d : Dataset G T)
    (all : Bool) : readable width pos all d = clear all d := by
  simp [readable, drain_exact, clear]

theorem preserves_default (width : Nat) (pos : 0 < width) (d : Dataset G T) :
    (readable width pos false d).unnamed = d.unnamed := rfl

#print axioms keeps_names
#print axioms different_from_drop
#print axioms stable_name_batch
#print axioms progress
#print axioms drain_exact
#print axioms transaction_equivalence
#print axioms preserves_default

end Garden.NamedClear
