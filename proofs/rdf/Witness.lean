import Std

/-!
# Finding the named graphs which assert a reported triple

A report already carries its source and other bindings. It might have
been filtered by type or a local assertion. The join adds one fresh
variable. The input list need not be unique. The graph field in an index
entry is none for the default graph and some name for an IRI or blank name.
The only index hypothesis in the main theorem is exactness of the SPO
prefix in one snapshot, in physical order. We prove equality of the whole
sequence, so dropping columns afterwards cannot discard multiplicities.
-/
namespace Garden.Witness

variable {T G R V : Type} [DecidableEq T]

abbrev Entry (Triple Name : Type) := Triple × Option Name

def range (data : List (Entry T G)) (t : T) :=
  data.filter (fun q => decide (q.1 = t))

def join (data : List (Entry T G)) (describe : R → T) (reports : List R) :=
  reports.flatMap fun r => data.filterMap fun q =>
    if q.1 = describe r then q.2.map (r, ·) else none

def probe (index : T → List (Entry T G)) (describe : R → T) (reports : List R) :=
  reports.flatMap fun r => ((index (describe r)).filterMap Prod.snd).map (r, ·)

theorem one (data : List (Entry T G)) (t : T) (r : R) :
    ((range data t).filterMap Prod.snd).map (r, ·) =
      data.filterMap (fun q => if q.1 = t then q.2.map (r, ·) else none) := by
  induction data with
  | nil => rfl
  | cons q rest ih =>
    obtain ⟨u,g⟩ := q
    by_cases eq : u = t
    · cases g <;> simp [range, eq] at * <;> exact ih
    · simp [range, eq] at *
      exact ih

theorem probe_exact (data : List (Entry T G)) (index : T → List (Entry T G))
    (describe : R → T) (reports : List R)
    (exactRange : ∀ t, index t = range data t) :
    probe index describe reports = join data describe reports := by
  simp only [probe, join, exactRange, one]

theorem projected (data : List (Entry T G)) (index : T → List (Entry T G))
    (describe : R → T) (reports : List R) (project : R × G → V)
    (exactRange : ∀ t, index t = range data t) :
    (probe index describe reports).map project =
      (join data describe reports).map project := by
  rw [probe_exact data index describe reports exactRange]

theorem named_only (data : List (Entry T G)) (describe : R → T) (reports : List R)
    (r : R) (g : G) :
    (r,g) ∈ join data describe reports ↔
      r ∈ reports ∧ (describe r, some g) ∈ data := by
  rw [join, List.mem_flatMap]
  constructor
  · rintro ⟨a,ha,h⟩
    obtain ⟨⟨t,b⟩,inData,pair⟩ := List.mem_filterMap.mp h
    by_cases eq : t = describe a
    · cases b with
      | none => simp [eq] at pair
      | some x =>
        simp [eq] at pair
        rcases pair with ⟨rfl, rfl⟩
        exact ⟨ha, eq ▸ inData⟩
    · simp [eq] at pair
  · rintro ⟨hr,hg⟩
    exact ⟨r,hr,List.mem_filterMap.mpr ⟨(describe r, some g),hg,by simp⟩⟩

theorem default_invisible (data : List (Entry T G)) (describe : R → T)
    (reports : List R) (t : T) :
    join ((t,none) :: data) describe reports = join data describe reports := by
  simp [join]

#print axioms one
#print axioms probe_exact
#print axioms projected
#print axioms named_only
#print axioms default_invisible
end Garden.Witness
