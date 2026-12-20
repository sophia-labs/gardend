import Std

/-!
# Preserving graph placement and refusing normalization

Terms have already passed through the parser. An input graph name may
be absent (default). Assume one renaming of blank nodes for the entire
input, exact authorization of graph names, atomic application of an
accepted stream, and the same deterministic literal encoding on the
temporary probe and in storage. The model does not cover parser changes
to escape sequences, language tags or empty graph declarations.

The adapter uses synthetic, distinct subjects for every literal. The
stored value may normalize even when another index gets that same
normalized value. Readback may be in arbitrary order. Batches restart
their numbering in separate, disjoint scratch stores.
-/

namespace Garden.DatasetLoad

variable {L G : Type}

def encoded (norm : L → L) (values : List L) : List (L × Nat) :=
  values.zipIdx.map fun p => (norm p.1, p.2)

def passes (values : List L) (probe : List (L × Nat)) : Prop :=
  ∀ p ∈ probe, values[p.2]? = some p.1

theorem no_collision (norm : L → L) (values : List L) :
    ((encoded norm values).map Prod.snd).Nodup := by
  simp only [encoded, List.map_map]
  change (values.zipIdx.map Prod.snd).Nodup
  rw [List.zipIdx_map_snd]
  exact List.nodup_range' _

theorem probe_exact (norm : L → L) (values : List L) (probe : List (L × Nat))
    (snapshot : probe.Perm (encoded norm values)) :
    passes values probe ↔ ∀ v ∈ values, norm v = v := by
  constructor
  · intro ok v hv
    have hv' : v ∈ values.zipIdx.map Prod.fst := by
      rw [List.zipIdx_map_fst]
      exact hv
    obtain ⟨⟨x, i⟩, h, rfl⟩ := List.mem_map.mp hv'
    have e := List.mem_zipIdx_iff_getElem?.mp h
    have step : (norm x, i) ∈ probe :=
      snapshot.mem_iff.mpr (List.mem_map.mpr ⟨(x,i), h, rfl⟩)
    exact Option.some.inj ((ok _ step).symm.trans e)
  · intro exactValue p hp
    obtain ⟨⟨x,i⟩, h, rfl⟩ := List.mem_map.mp (snapshot.mem_iff.mp hp)
    have hx : x ∈ values := by
      have v : x ∈ values.zipIdx.map Prod.fst := List.mem_map.mpr ⟨(x,i), h, rfl⟩
      rwa [List.zipIdx_map_fst] at v
    change values[i]? = some (norm x)
    rw [exactValue x hx]
    exact List.mem_zipIdx_iff_getElem?.mp h

theorem batching (norm : L → L) (batches : List (List L)) :
    (∀ b ∈ batches, ∀ v ∈ b, norm v = v) ↔
      ∀ v ∈ batches.flatten, norm v = v := by
  simp only [List.mem_flatten]
  constructor
  · rintro each v ⟨b, hb, hv⟩
    exact each b hb v hv
  · intro all b hb v hv
    exact all v ⟨b,hb,hv⟩

-- Payload abstracts the entire triple with its optional innermost literal.
structure Quad (Name Payload Literal : Type) where
  graph : Option Name
  body : Payload
  value : Option Literal

variable {P : Type}

def source (q : Quad G P L) (norm : L → L) : Quad G P L :=
  { q with value := q.value.map norm }

def admissible (allowed : Option G → Prop) (norm : L → L) (rows : List (Quad G P L)) :=
  (∀ q ∈ rows, allowed q.graph) ∧
  (∀ q ∈ rows, ∀ v ∈ q.value, norm v = v)

noncomputable def load (allowed : Option G → Prop) (norm : L → L)
    (rows : List (Quad G P L)) : Option (List (Quad G P L)) :=
  open Classical in
    if admissible allowed norm rows then some (rows.map (source · norm)) else none

theorem keep_names (rows : List (Quad G P L)) (norm : L → L) :
    (rows.map (source · norm)).map Quad.graph = rows.map Quad.graph := by
  rw [List.map_map]
  rfl

theorem accepted (allowed : Option G → Prop) (norm : L → L)
    (rows : List (Quad G P L)) (valid : admissible allowed norm rows) :
    load allowed norm rows = some rows := by
  simp only [load, valid, ↓reduceIte, Option.some.injEq]
  suffices h : rows.map (source · norm) = rows.map id by simpa using h
  apply List.map_congr_left
  intro q hq
  have every := valid.2 q hq
  obtain ⟨g,b,_ | v⟩ := q
  · rfl
  · have eq : norm v = v := every v rfl
    simp [source, eq]

theorem refuse_all (allowed : Option G → Prop) (norm : L → L)
    (rows : List (Quad G P L)) (q : Quad G P L) (present : q ∈ rows)
    (bad : ¬allowed q.graph ∨ ∃ v ∈ q.value, norm v ≠ v) :
    load allowed norm rows = none := by
  have failed : ¬admissible allowed norm rows := by
    intro ok
    rcases bad with denied | ⟨v,h,diff⟩
    · exact denied (ok.1 q present)
    · exact diff (ok.2 q present v h)
  simp [load, failed]

#print axioms no_collision
#print axioms probe_exact
#print axioms batching
#print axioms keep_names
#print axioms accepted
#print axioms refuse_all
end Garden.DatasetLoad
