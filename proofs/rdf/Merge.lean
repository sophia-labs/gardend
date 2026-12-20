import Std

/-!
# SPARQL §13.2. Multiple default sources

A term may itself contain a triple term. Blank node identity in a merge is
the pair of source identity and original label. The implementation uses
fresh representatives for these pairs. We assume the store is a set per
graph, the logical view is stable for a scan, fresh representatives are
injective and distinct from unscoped names, and index membership is exact.
-/
namespace Garden.Merge

inductive Term (B A : Type) where
  | blank (b : B)
  | atom (a : A)
  | triple (s : Term B A) (p : A) (o : Term B A)
deriving DecidableEq

variable {B A G X : Type}

def scope (g : G) : Term B A → Term (G × B) A
  | .atom a => .atom a
  | .blank b => .blank (g, b)
  | .triple s p o => .triple (scope g s) p (scope g o)

def forget : Term (G × B) A → Term B A
  | .atom a => .atom a
  | .blank b => .blank b.2
  | .triple s p o => .triple (forget s) p (forget o)

def ground : Term B A → Prop
  | .atom _ => True
  | .blank _ => False
  | .triple s _ o => ground s ∧ ground o

theorem round_trip (g : G) (x : Term B A) : forget (scope g x) = x := by
  induction x with
  | atom | blank => rfl
  | triple s p o hs ho => simp [scope, forget, hs, ho]

theorem equal_scopes (g h : G) (x : Term B A) :
    scope g x = scope h x ↔ g = h ∨ ground x := by
  induction x with
  | atom | blank => simp [scope, ground]
  | triple s p o hs ho =>
    simp only [scope, Term.triple.injEq, hs, ho, ground]
    grind

/-- Only a ground term can be shared across different sources. A bound
variable can always be translated back to its original at the same source. -/
theorem scoped_key (g h : G) (x y : Term B A) :
    scope g x = scope h y ↔ x = y ∧ (g = h ∨ ground x) := by
  constructor
  · intro same
    have e : x = y := by
      simpa only [round_trip] using congrArg forget same
    subst y
    exact ⟨rfl, (equal_scopes g h x).mp same⟩
  · rintro ⟨rfl, h⟩
    exact (equal_scopes _ _ _).mpr h

variable [DecidableEq X]

/-- The first contributing graph emits a triple. 'prior' is logical
membership in the preceding sources, answered by index probes in Rust. -/
def scan (prior : List X) : List (List X) → List X
  | [] => []
  | xs :: xss => xs.filter (fun x => decide (x ∉ prior)) ++ scan (xs ++ prior) xss

theorem membership (x : X) (prior : List X) (sources : List (List X)) :
    x ∈ scan prior sources ↔ x ∈ sources.flatten ∧ x ∉ prior := by
  induction sources generalizing prior with
  | nil => simp [scan]
  | cons xs rest ih =>
    simp only [scan, List.mem_append, List.mem_filter, decide_eq_true_eq, ih, List.flatten_cons]
    grind

theorem unique (prior : List X) (sources : List (List X))
    (sets : ∀ xs ∈ sources, xs.Nodup) :
    (scan prior sources).Nodup := by
  induction sources generalizing prior with
  | nil => simp [scan]
  | cons xs rest ih =>
    rw [scan, List.nodup_append]
    refine ⟨(sets xs (by simp)).filter _, ih _ (fun ys h => sets ys (by simp [h])), ?_⟩
    rintro x hx y hy rfl
    have first := (List.mem_filter.mp hx).1
    have later := (membership _ _ _).mp hy
    exact later.2 (List.mem_append_left _ first)

/-- The merge is a set before evaluation. Projection afterwards may
introduce equal rows and retains their full multiplicity. -/
theorem multiplicity (x : X) (sources : List (List X))
    (sets : ∀ xs ∈ sources, xs.Nodup) :
    (scan [] sources).count x = if x ∈ sources.flatten then 1 else 0 := by
  rw [List.nodup_iff_count_eq_ite.mp (unique [] sources sets) x]
  simp [membership]

theorem projected_length (f : X → A) (sources : List (List X)) :
    ((scan [] sources).map f).length = (scan [] sources).length :=
  List.length_map f

#print axioms round_trip
#print axioms equal_scopes
#print axioms scoped_key
#print axioms membership
#print axioms unique
#print axioms multiplicity
#print axioms projected_length
end Garden.Merge
