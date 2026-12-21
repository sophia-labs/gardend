import Std

/-!
SPARQL 1.1 §18.2.2. The empty BGP introduced while translating a
group is a join identity. Eliminating it too early can change the FILTER
seen at the root of OPTIONAL. Separate the immediate condition from the
right operand, then eliminate identities.

Model the relevant fragment after collecting the direct filters of
each group into one predicate. Opaque atoms include a subquery. We
do not model tokenization, triple syntax, the optimizer or evaluation
of expressions. A pure filter accepts exactly rows with a true effective
boolean value. A bag is a list so equality below preserves multiplicity.
-/
namespace Garden.OptionalScope

inductive Pattern (A F : Type) where
  | unit
  | atom (a : A)
  | join (l r : Pattern A F)
  | filter (p : F) (body : Pattern A F)

inductive SyntaxTree (A F : Type) where
  | empty
  | leaf (a : A)
  | concat (x y : SyntaxTree A F)
  | group (body : SyntaxTree A F) (condition : Option F)

variable {A F R : Type}

def wrap (g : Pattern A F) : Option F → Pattern A F
  | none => g
  | some p => .filter p g

def merge : Pattern A F → Pattern A F → Pattern A F
  | .unit, r => r
  | l, .unit => l
  | l, r => .join l r

-- First perform the literal translation with the leading empty BGP.
def spec : SyntaxTree A F → Pattern A F
  | .empty => .unit
  | .leaf a => .atom a
  | .concat x y => .join (spec x) (spec y)
  | .group x f => wrap (.join .unit (spec x)) f

def prune : Pattern A F → Pattern A F
  | .unit => .unit
  | .atom a => .atom a
  | .join l r => merge (prune l) (prune r)
  | .filter p x => .filter p (prune x)

def split : Pattern A F → Pattern A F × Option F
  | .filter p x => (x, some p)
  | x => (x, none)

-- Alternatively, simplify during parsing. A nested group becomes a
-- full pattern before its parent can inspect the parent's own filters.
def compile : SyntaxTree A F → Pattern A F
  | .empty => .unit
  | .leaf a => .atom a
  | .concat l r => merge (compile l) (compile r)
  | .group x f => wrap (compile x) f

theorem compile_prune (x : SyntaxTree A F) :
    compile x = prune (spec x) := by
  induction x with
  | empty | leaf => rfl
  | concat _ _ a b => simp [compile, spec, prune, a, b]
  | group x f ih => cases f <;> simp [compile, spec, wrap, prune, ih, merge]

-- The compiled operand and condition agree with translating OPTIONAL
-- before simplification, even at arbitrary nesting depth.
theorem direct_condition (x : SyntaxTree A F) (f : Option F) :
    let pair := split (spec (.group x f))
    (compile x, f) = (prune pair.1, pair.2) := by
  cases f <;> simp [spec, split, wrap, prune, compile_prune, merge]

theorem cannot_peel_after_simplification (a : A) (f : F) :
    let x := SyntaxTree.group (.leaf a) (some f)
    split (compile (.group x none)) ≠ (compile x, none) := by
  simp [compile, wrap, split]

-- Print the braces of every algebraic Filter. A left-join condition
-- itself prints directly in the optional group.
def pretty : Pattern A F → SyntaxTree A F
  | .unit => .empty
  | .atom a => .leaf a
  | .join x y => .concat (pretty x) (pretty y)
  | .filter p x => .group (pretty x) (some p)

theorem printed (p : Pattern A F) : compile (pretty p) = prune p := by
  induction p with
  | unit | atom => rfl
  | join _ _ a b => simp [pretty, compile, prune, a, b]
  | filter _ _ h => simp [pretty, compile, wrap, h, prune]

variable (inputs : A → List R) (emptyRow : R) (join : R → R → List R) (accept : F → R → Bool)

def eval : Pattern A F → List R
  | .unit => [emptyRow]
  | .atom a => inputs a
  | .join x y =>
      (eval x).flatMap fun a => (eval y).flatMap (join a)
  | .filter p x => (eval x).filter (accept p)

variable (leftUnit : ∀ r, join emptyRow r = [r])
variable (rightUnit : ∀ r, join r emptyRow = [r])

private theorem flat_self (xs : List R) : (xs.flatMap fun x => [x]) = xs := by
  induction xs <;> simp_all

local notation "readBag" => eval inputs emptyRow join accept

include leftUnit rightUnit in
theorem remove_unit (l r : Pattern A F) :
    readBag (merge l r) = readBag (.join l r) := by
  have left : join emptyRow = fun r => [r] := funext leftUnit
  cases l <;> cases r <;> simp only [merge, eval, List.flatMap_cons,
    List.flatMap_nil, List.append_nil, left, rightUnit, flat_self]

include leftUnit rightUnit in
theorem preserve_bag (p : Pattern A F) :
    readBag (prune p) = readBag p := by
  induction p with
  | unit | atom => rfl
  | join l r a b =>
      rw [prune, remove_unit inputs emptyRow join accept leftUnit rightUnit]
      simp only [eval, a, b]
  | filter _ _ h => simp only [prune, eval, h]

-- For each left row, keep every match or, if there is none, that row
-- once. The filter here operates on the *joined* solution.
def leftMatches (f : Option F) (l : R) (rs : List R) :=
  let hits := (rs.flatMap (join l)).filter fun x => f.all fun p => accept p x
  if hits.isEmpty then [l] else hits

include leftUnit rightUnit in
theorem optional_round_trip (ls : List R) (p : Pattern A F) (f : Option F) :
    (ls.flatMap fun l => leftMatches join accept f l (readBag (compile (pretty p)))) =
    (ls.flatMap fun l => leftMatches join accept f l (readBag p)) := by
  simp only [printed, preserve_bag inputs emptyRow join accept leftUnit rightUnit]

#print axioms compile_prune
#print axioms direct_condition
#print axioms cannot_peel_after_simplification
#print axioms printed
#print axioms remove_unit
#print axioms preserve_bag
#print axioms optional_round_trip

end Garden.OptionalScope
