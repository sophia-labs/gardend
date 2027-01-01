import Std

/-!
# Read-only SPARQL Protocol boundary

Model the decision after credential verification, URI and media-range
parsing. A graph ID selects a Garden. RDF graph names select data inside
that Garden. The byte model starts with the chunks a successful serializer
would emit, including its headers and trailer. TLS, OAuth, the router,
the serializer and the evaluator are outside this model.
-/

namespace Garden.Protocol

structure Dataset (Name : Type) where
  defaults : List Name
  named : List Name

structure Grant (Id : Type) where
  privateRead : Bool
  queryScope : Bool
  reaches : Id → Bool
  door : Option Id

variable {Id Name : Type} [DecidableEq Id]

def target (grant : Grant Id) (path : Id) (query : Dataset Name)
    (protocol : Option (Dataset Name)) : Option (Id × Dataset Name) :=
  if grant.privateRead && grant.queryScope && grant.reaches path &&
      (grant.door.isNone || decide (grant.door = some path))
  then some (path, protocol.getD query)
  else none

theorem bound (grant : Grant Id) (path id : Id) (q chosen : Dataset Name)
    (p : Option (Dataset Name)) (h : target grant path q p = some (id, chosen)) :
    id = path ∧ grant.privateRead ∧ grant.queryScope ∧ grant.reaches id ∧
      (grant.door = none ∨ grant.door = some id) ∧ chosen = p.getD q := by
  unfold target at h
  split at h
  next auth =>
    cases h
    simp at auth
    exact ⟨rfl, auth.1.1.1, auth.1.1.2, auth.1.2, auth.2, rfl⟩
  next => contradiction

theorem override (grant : Grant Id) (path : Id) (a b p : Dataset Name) :
    target grant path a (some p) = target grant path b (some p) := by
  simp [target]

theorem no_named_leak (grant : Grant Id) (path id : Id)
    (q output : Dataset Name) (defaults : List Name)
    (h : target grant path q (some ⟨defaults, []⟩) = some (id, output)) :
    output.named = [] := by
  rw [(bound grant path id q output _ h).2.2.2.2.2]
  rfl

/-- One store snapshot supplies both membership and rows. The default
graph exists even in an otherwise empty dataset. -/
structure Snapshot (Label Triple : Type) where
  defaultRows : List Triple
  namedRows : Label → Option (List Triple)

def graph {Label Triple : Type} (s : Snapshot Label Triple) :
    Option Label → Option (List Triple)
  | none => some s.defaultRows
  | some label => s.namedRows label

theorem default_present {Label Triple : Type} (s : Snapshot Label Triple) :
    (graph s none).isSome := by simp [graph]

theorem empty_distinguished {Label Triple : Type} (s : Snapshot Label Triple)
    (empty missing : Label) (he : s.namedRows empty = some [])
    (hm : s.namedRows missing = none) :
    graph s (some empty) ≠ graph s (some missing) := by
  simp [graph, he, hm]

#print axioms default_present
#print axioms empty_distinguished

abbrev Bytes := List UInt8

def appendAll (cap : Nat) (acc : Bytes) : List Bytes → Option Bytes
  | [] => some acc
  | chunk :: tail =>
    if chunk.length ≤ cap - acc.length then appendAll cap (acc ++ chunk) tail
    else none

theorem writes (cap : Nat) (chunks : List Bytes) (initial out : Bytes)
    (valid : initial.length ≤ cap) :
    appendAll cap initial chunks = some out ↔
      out = initial ++ chunks.flatten ∧ out.length ≤ cap := by
  induction chunks generalizing initial with
  | nil =>
    simp [appendAll, eq_comm]
    grind
  | cons next more ih =>
    simp only [appendAll, List.flatten_cons]
    split
    next fits =>
      have valid' : (initial ++ next).length ≤ cap := by
        rw [List.length_append]
        omega
      rw [ih _ valid', List.append_assoc]
    next full =>
      simp only [reduceCtorEq, false_iff, not_and]
      intro eq
      rw [eq, List.length_append, List.length_append]
      omega

/-- There is no success result carrying a truncated prefix. -/
def publish (rows maxRows cap : Nat) (chunks : List Bytes) :=
  if rows ≤ maxRows then appendAll cap [] chunks else none

theorem complete (rows maxRows cap : Nat) (chunks : List Bytes) (out : Bytes) :
    publish rows maxRows cap chunks = some out ↔
      rows ≤ maxRows ∧ out = chunks.flatten ∧ out.length ≤ cap := by
  unfold publish
  split
  next h => simp [h, writes cap chunks [] out (by simp)]
  next h => simp [h]

/-- For a single offered format, the most specific matching range
governs. Among identical specificities prefer higher quality. -/
structure Score where
  specificity : Nat
  quality : Nat

def preferred (a b : Score) : Score :=
  if b.specificity > a.specificity ∨
      (a.specificity = b.specificity ∧ b.quality > a.quality) then b else a

theorem best (ranges : List Score) (seed : Score) :
    let result := ranges.foldl preferred seed
    (result = seed ∨ result ∈ ranges) ∧
    ∀ x, x = seed ∨ x ∈ ranges →
      (x.specificity < result.specificity ∨
       (x.specificity = result.specificity ∧ x.quality ≤ result.quality)) := by
  induction ranges generalizing seed with
  | nil => simp
  | cons r rs ih =>
    simp only [List.foldl_cons, List.mem_cons]
    have step := ih (preferred seed r)
    unfold preferred at *
    split at * <;> grind

/-- If the most specific range excludes this type, every less specific
wildcard is irrelevant, regardless of order and quality. -/
theorem excluded (ranges : List Score) (r : Score) (hit : r ∈ ranges)
    (no : r.quality = 0)
    (strict : ∀ x ∈ ranges, x = r ∨ x.specificity < r.specificity) :
    (ranges.foldl preferred ⟨0, 0⟩).quality = 0 := by
  have res := best ranges ⟨0, 0⟩
  have dominates := res.2 r (.inr hit)
  rcases res.1 with hz | hr
  · rw [hz]
  · rcases strict _ hr with he | hl
    · rw [he, no]
    · omega

#print axioms bound
#print axioms override
#print axioms no_named_leak
#print axioms writes
#print axioms complete
#print axioms best
#print axioms excluded
end Garden.Protocol
