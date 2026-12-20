import Std

/-!
# Named graph page laws

This is a model of finite RocksDB byte keys, their lexicographic ordering,
ordered graph enumerations and the private page cache. We assume a consistent
snapshot and an injective, prefix-free encoding of each graph name. These
assumptions are tested at the storage boundary. No assumption about fixed
key width, number of graphs, uniqueness of VALUES, or page count is needed.
-/

namespace Garden.RdfPages
abbrev ByteKey := List (Fin 256)

/-- Seek to the last emitted key followed by the minimum byte. The result
is the entire strict suffix, including extensions of the last key. -/
theorem seek_strict (last next : ByteKey) :
    last ++ [0] ≤ next ↔ last < next := by
  induction last generalizing next with
  | nil =>
    cases next with
    | nil => simp
    | cons b bs =>
      simp [List.cons_le_cons_iff]
      omega
  | cons a rest ih =>
    cases next with
    | nil => simp
    | cons b bs => simp [List.cons_le_cons_iff, List.cons_lt_cons_iff, ih]

/-- Increment the rightmost byte below FF, dropping trailing FF bytes.
No upper bound is used for an empty or all-FF prefix. -/
def upper : ByteKey → Option ByteKey
  | [] => none
  | b :: rest =>
    match upper rest with
    | some inc => some (b :: inc)
    | none =>
      if h : b.val + 1 < 256 then some [⟨b.val + 1, h⟩] else none

def below (w : ByteKey) : Option ByteKey → Prop
  | none => True
  | some top => w < top

/-- The range includes all and only the keys with the chosen prefix. -/
theorem range_iff (p w : ByteKey) :
    (p ≤ w ∧ below w (upper p)) ↔ ∃ t, w = p ++ t := by
  induction p generalizing w with
  | nil => simp [upper, below]
  | cons a rest ih =>
    cases w with
    | nil => simp
    | cons b bs =>
      have tail := ih bs
      cases h : upper rest with
      | none =>
        simp [h, below] at tail
        by_cases k : a.val + 1 < 256
        · simp [upper, h, k, below, List.cons_le_cons_iff,
                List.cons_lt_cons_iff, ← tail]
          constructor
          · rintro ⟨h₁ | ⟨e, le⟩, h₂⟩
            · have : b.val < a.val + 1 := h₂
              omega
            · exact ⟨e.symm, le⟩
          · rintro ⟨rfl, le⟩
            exact ⟨.inr ⟨rfl, le⟩, Nat.lt_succ_self _⟩
        · simp [upper, h, k, below, List.cons_le_cons_iff, ← tail]
          constructor
          · rintro (h₁ | ⟨e, le⟩)
            · omega
            · exact ⟨e.symm, le⟩
          · rintro ⟨rfl, le⟩
            exact .inr ⟨rfl, le⟩
      | some bound =>
        simp [h, below] at tail
        simp [upper, h, below, List.cons_le_cons_iff,
              List.cons_lt_cons_iff, ← tail]
        constructor
        · rintro ⟨h₁ | ⟨e, le⟩, h₂ | ⟨e', lt⟩⟩
          · omega
          · omega
          · omega
          · exact ⟨e', le, lt⟩
        · rintro ⟨rfl, le, lt⟩
          exact ⟨.inr ⟨rfl, le⟩, .inr ⟨rfl, lt⟩⟩

#print axioms seek_strict
#print axioms range_iff
end Garden.RdfPages

namespace Garden.RdfPages

def seek (last : ByteKey) (keys : List ByteKey) :=
  keys.filter (fun x => decide (last ++ [0] ≤ x))

/-- RocksDB returns keys in strict lexicographic order in a snapshot.
Resuming a single graph's range returns exactly its unread keys. -/
theorem seek_suffix (before after : List ByteKey) (last : ByteKey)
    (ordered : (before ++ last :: after).Pairwise (· < ·)) :
    seek last (before ++ last :: after) = after := by
  rw [List.pairwise_append, List.pairwise_cons] at ordered
  obtain ⟨_, ⟨later, _⟩, earlier⟩ := ordered
  have skip : seek last before = [] := by
    apply List.filter_eq_nil_iff.mpr
    intro x hx
    exact fun e => List.lt_asymm (earlier x hx last (by simp))
      ((seek_strict last x).mp (of_decide_eq_true e))
  have keep : seek last after = after := by
    apply List.filter_eq_self.mpr
    intro x hx
    exact decide_eq_true ((seek_strict last x).mpr (later x hx))
  unfold seek at *
  rw [List.filter_append, skip, List.nil_append, List.filter_cons, keep]
  simp [seek_strict]

variable {Graph Row : Type}

/-- The same graph may appear on both sides of the marked occurrence.
Using the graph ordinal makes the logical and physical positions agree,
including at the end of a graph and through intervening empty graphs. -/
theorem resume (rows : Graph → List ByteKey) (left right : List Graph)
    (g : Graph) (before after : List ByteKey) (last : ByteKey)
    (eq : rows g = before ++ last :: after)
    (ordered : (rows g).Pairwise (· < ·)) :
    ((left ++ g :: right).flatMap rows).drop
      ((left.flatMap rows).length + (before.length + 1)) =
    seek last (rows g) ++ right.flatMap rows := by
  rw [List.flatMap_append, ← List.drop_drop, List.drop_left, List.flatMap_cons, eq]
  rw [eq] at ordered
  rw [seek_suffix before after last ordered, List.append_assoc,
      ← List.drop_drop, List.drop_left]
  rfl

theorem multiplicity [BEq Row] (rows : Graph → List Row) (graphs : List Graph) (r : Row) :
    (graphs.flatMap rows).count r = (graphs.map (fun g => (rows g).count r)).sum :=
  List.count_flatMap

/-- Looking ahead never loses the extra item. Evicting a bookmark in the
middle of a traversal only makes the next drop more expensive. -/
theorem adjacent (xs : List Row) (start n m : Nat) :
    (xs.drop start).take n ++ (xs.drop (start + n)).take m =
    (xs.drop start).take (n + m) := by
  rw [List.take_add, List.drop_drop]

theorem whole (xs : List Row) (start n : Nat) :
    (xs.drop start).take n ++ xs.drop (start + n) = xs.drop start := by
  rw [← List.drop_drop]
  exact List.take_append_drop _ _

#print axioms seek_suffix
#print axioms resume
#print axioms multiplicity
#print axioms adjacent
#print axioms whole
end Garden.RdfPages

namespace Garden.RdfPages

/-- A record with several subjects or objects can produce multiple rows.
The bookmark is after the last completely consumed anchor. It may then
need to skip some answers generated by the next anchor. No property of
the expansion other than stability in the same snapshot is needed. -/
theorem resume_group {Row : Type} (expand : ByteKey → List Row)
    (before after : List ByteKey) (last : ByteKey)
    (ordered : (before ++ last :: after).Pairwise (· < ·))
    (earlierGraphs laterGraphs : List Row) (inGroup : Nat) :
    (earlierGraphs ++ ((before ++ last :: after).flatMap expand ++ laterGraphs)).drop
      (earlierGraphs.length + (((before ++ [last]).flatMap expand).length + inGroup)) =
    ((seek last (before ++ last :: after)).flatMap expand ++ laterGraphs).drop inGroup := by
  rw [seek_suffix before after last ordered, ← List.drop_drop, List.drop_left]
  have join : before ++ last :: after = (before ++ [last]) ++ after := by simp
  rw [join, List.flatMap_append (xs := before ++ [last]) (ys := after),
      List.append_assoc, ← List.drop_drop, List.drop_left]

/-- At the first anchor in a range the bookmark has no preceding key. -/
theorem resume_first {Row : Type} (earlier current later : List Row) (skip : Nat) :
    (earlier ++ (current ++ later)).drop (earlier.length + skip) =
    (current ++ later).drop skip := by
  rw [← List.drop_drop, List.drop_left]

#print axioms resume_group
#print axioms resume_first
end Garden.RdfPages
