import Std

/-!
# Counting a bag of graph matches on one immutable snapshot

The implementation admits a bound column only when the projected pattern
guarantees it on every match. These lemmas model the reduction after
that check. A grouped result emits the positive buckets only. The implicit
group, on the other hand, returns one integer even on no matches.

G can be a single name or an ordered pair (report graph, assertion graph).
Identifiers compared inside the read are assumed to identify names
faithfully. No assertion about the storage codec is made here.
-/
namespace Garden.Tally

variable {G R K I : Type}

def bucket [DecidableEq K] (key : R → K) (k : K) (rows : List R) :=
  (rows.filter fun r => decide (key r = k)).length

/-- Each store visit adds to exactly the addressed bucket. No DISTINCT. -/
def bump [DecidableEq K] (key : R → K) (hist : K → Nat) (r : R) :=
  fun k => hist k + if key r = k then 1 else 0

theorem visits [DecidableEq K] (key : R → K) (k : K) (rows : List R)
    (hist : K → Nat) :
    (rows.foldl (bump key) hist) k = hist k + bucket key k rows := by
  induction rows generalizing hist with
  | nil => simp [bucket]
  | cons r rest ih =>
    rw [List.foldl_cons, ih]
    by_cases eq : key r = k <;> simp [bucket, bump, eq] <;> omega

/-- Global COUNT, including over an empty bag. A bound projection may
identify different solutions without changing their multiplicity. -/
theorem implicit (rows : List R) (f : R → K) :
    ((rows.map f).foldl (bump (fun _ => ())) (fun _ => 0)) () = rows.length := by
  simp only [visits, Nat.zero_add, bucket]
  rw [List.filter_eq_self.mpr (by simp), List.length_map]

theorem no_phantom [DecidableEq K] (key : R → K) (k : K) (rows : List R) :
    0 < (rows.foldl (bump key) (fun _ => 0)) k ↔ ∃ r ∈ rows, key r = k := by
  simp only [visits, Nat.zero_add, bucket, List.length_pos_iff_exists_mem]
  simp [List.mem_filter]

theorem encoded [DecidableEq K] [DecidableEq I] (encode : K → I)
    (faithful : ∀ a b, encode a = encode b ↔ a = b)
    (key : R → K) (k : K) (rows : List R) :
    bucket (encode ∘ key) (encode k) rows = bucket key k rows := by
  simp [bucket, faithful]

/-- Reducing one VALUES range to one weighted scan is valid only for
the same graph at the same revision, i.e. the same list of rows. -/
theorem repeated [DecidableEq K] (key : R → K) (k : K) (rows : List R) (n : Nat) :
    bucket key k (List.replicate n rows).flatten = n * bucket key k rows := by
  induction n with
  | zero => simp [bucket]
  | succ n ih =>
    unfold bucket at *
    rw [List.replicate_succ, List.flatten_cons, List.filter_append,
      List.length_append, ih, Nat.succ_mul, Nat.add_comm]

/-- Sum per source, including all witnesses in the same source. -/
theorem probes [DecidableEq K] (key : R → K) (k : K)
    (probe : G → List R) (ranges : List G) :
    bucket key k (ranges.flatMap probe) =
      (ranges.map fun g => bucket key k (probe g)).sum := by
  induction ranges with
  | nil => rfl
  | cons g rest ih =>
    unfold bucket at *
    simp only [List.flatMap_cons, List.filter_append, List.length_append, List.map_cons, List.sum_cons, ih]

/-- A row belonging to a different witness graph does not contribute
to this ordered pair, even when the reporting graph agrees. -/
theorem pairs [DecidableEq G] (source witness : R → G)
    (fromGraph inGraph : G) (rows : List R) :
    bucket (fun r => (source r, witness r)) (fromGraph, inGraph) rows =
      ((rows.filter fun r => decide (source r = fromGraph)).filter
        fun r => decide (witness r = inGraph)).length := by
  simp [bucket, List.filter_filter, Bool.and_comm]

/-- Greater scan cost or an unrepresentable key forces a complete retry.
A prefix that happens to contain all keys still must not supply counts. -/
def publish (complete : Bool) (fallback partialRows : List R) :=
  if complete then partialRows else fallback

theorem only_complete (whole candidate : List R) (accepted : Bool)
    (guard : accepted = true → candidate = whole) :
    publish accepted whole candidate = whole := by
  cases accepted <;> simp_all [publish]

#print axioms visits
#print axioms implicit
#print axioms no_phantom
#print axioms encoded
#print axioms repeated
#print axioms probes
#print axioms pairs
#print axioms only_complete
end Garden.Tally
