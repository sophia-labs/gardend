import Std

/-!
# Index selection

Components below are atoms, before binary encoding. The encoding must be
injective and self-delimiting. Each of the six physical indexes contains
exactly the named quads. The default graph has separate indexes. Repeated variables require
an equality check and are excluded from the range scan. The Statement model
specifies which joins may further expand or filter a range.
-/

namespace Garden.NamedPattern

variable {Term : Type}

structure Pattern (τ : Type) where
  graph : Option τ
  subject : Option τ
  predicate : Option τ
  object : Option τ

structure Quad (τ : Type) where
  graph : τ
  subject : τ
  predicate : τ
  object : τ

/-- Start with P if P is bound and S is free. Otherwise use O if O
is bound and P is free. SPO covers the remaining cases. -/
def rotate (p : Pattern Term) (s r o : α) : List α :=
  match p.subject.isSome, p.predicate.isSome, p.object.isSome with
  | false, true, _ => [r,o,s]
  | _, false, true => [o,s,r]
  | _, _, _ => [s,r,o]

def fixed (p : Pattern Term) : List Term :=
  p.graph.toList ++ (rotate p p.subject p.predicate p.object).filterMap id

def key (p : Pattern Term) (q : Quad Term) : List Term :=
  let terms := rotate p q.subject q.predicate q.object
  if p.graph.isSome || (fixed p).isEmpty then q.graph :: terms else terms ++ [q.graph]

def accepts (v : Option Term) (t : Term) : Prop :=
  match v with
  | some x => t = x
  | none => True

def matchesPattern (p : Pattern Term) (q : Quad Term) : Prop :=
  accepts p.graph q.graph ∧ accepts p.subject q.subject ∧
  accepts p.predicate q.predicate ∧ accepts p.object q.object

/-- All 16 binding masks, over arbitrary RDF terms. -/
theorem prefix_exact (p : Pattern Term) (q : Quad Term) :
    (∃ tail, key p q = fixed p ++ tail) ↔ matchesPattern p q := by
  obtain ⟨g,s,r,o⟩ := p
  cases g <;> cases s <;> cases r <;> cases o <;>
    simp [key, fixed, rotate, matchesPattern, accepts, and_left_comm, and_comm]

/-- Projection can identify distinct solutions. It still emits one binding
per solution. No injectivity assumption on the projection is needed. -/
theorem projected_page {Row View : Type} (project : Row → View)
    (xs : List Row) (offset size : Nat) :
    ((xs.map project).drop offset).take size =
      ((xs.drop offset).take size).map project := by
  simp [List.map_drop, List.map_take]

theorem projected_size {Row View : Type} (project : Row → View) (xs : List Row) :
    (xs.map project).length = xs.length := by simp

#print axioms projected_page
#print axioms projected_size
#print axioms prefix_exact
end Garden.NamedPattern
