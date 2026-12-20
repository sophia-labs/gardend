import Std

/-!
# One dataset, a solution slice and a page

The input of the projection is the ordered output of the witness lookup
in Witness.lean. Each match carries its assertion graph and the other
bindings. The reporting graph comes from the current range. Neither the
list of ranges nor the matches have a distinctness hypothesis.
-/
namespace Garden.NamedSlice

variable {G R A : Type}

def pairs (ranges : List G) (found : G → List (G × R)) :=
  ranges.flatMap fun g => (found g).map (g, ·)

def restrictedPairs (allows : G → Bool) (ranges : List G) (found : G → List (G × R)) :=
  pairs (ranges.filter allows) (fun g => (found g).filter (fun hit => allows hit.1))

/-- Filtering the selected ranges first and the witness inside the probe
gives exactly the two-sided dataset restriction before projection. -/
theorem probe_scope (allows : G → Bool) (ranges : List G) (found : G → List (G × R)) :
    restrictedPairs allows ranges found =
      (pairs ranges found).filter (fun x => allows x.1 && allows x.2.1) := by
  induction ranges with
  | nil => rfl
  | cons g rest ih =>
    unfold restrictedPairs pairs at *
    cases h : allows g <;>
      simp [List.filter_map, h, Function.comp_def, ih]

/-- A repeated FROM NAMED entry cannot turn a single checked graph into
multiple matches. Repeated *input* rows from VALUES still survive. -/
theorem ranges_preserve_bag [DecidableEq G] (names ranges : List G) :
    ranges.filter (fun g => decide (g ∈ names.eraseDups)) =
      ranges.filter (fun g => decide (g ∈ names)) := by
  simp [List.mem_eraseDups]

def slice (xs : List A) (start amount : Nat) :=
  (xs.drop start).take amount

/-- Only a cold replay adds the user's offset to the page offset.
A resumed traversal consumes a precomputed suffix instead. -/
theorem page (xs : List A) (start amount cursor size : Nat) :
    slice (slice xs start amount) cursor size =
      (xs.drop (start + cursor)).take (min size (amount - cursor)) := by
  simp only [slice, List.drop_take, List.drop_drop, List.take_take]

theorem resume (xs suffix : List A) (start amount cursor size : Nat)
    (exactSuffix : suffix = xs.drop (start + cursor)) :
    suffix.take (min size (amount - cursor)) =
      slice (slice xs start amount) cursor size := by
  rw [exactSuffix, page]

/-- A continuation requires another row and some of the user's LIMIT
left. Reaching the end inside one report is sufficient to stop. -/
theorem has_next (xs : List A) (start amount cursor size : Nat) :
    cursor + size < (slice xs start amount).length ↔
      size < amount - cursor ∧ size < (xs.drop (start + cursor)).length := by
  simp only [slice, List.length_take, List.length_drop]
  omega

theorem end_of_limit (xs : List A) (start amount cursor size : Nat)
    (last : amount ≤ cursor + size) :
    (slice xs start amount).drop (cursor + size) = [] := by
  apply List.drop_eq_nil_of_le
  rw [slice, List.length_take]
  omega

theorem no_limit (xs : List A) (start cursor size : Nat) :
    slice (xs.drop start) cursor size = (xs.drop (start + cursor)).take size := by
  rw [slice, List.drop_drop]

/-- Projecting away either or both graph names does not change which
matching pairs belong to a given page, even if all bindings coincide. -/
theorem project (xs : List R) (f : R → A) (start amount cursor size : Nat) :
    slice (slice (xs.map f) start amount) cursor size =
      (slice (slice xs start amount) cursor size).map f := by
  simp only [slice, List.map_drop, List.map_take]

#print axioms probe_scope
#print axioms ranges_preserve_bag
#print axioms page
#print axioms resume
#print axioms has_next
#print axioms end_of_limit
#print axioms no_limit
#print axioms project
end Garden.NamedSlice
