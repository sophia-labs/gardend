import Std

/-!
A string's storage class cannot decide whether a solution survives.
Model the SPARQL effective boolean value (EBV) of a bound xsd:string
by testing its UTF-8 byte list for emptiness. Include missing bindings
and type errors, so moving a lookup under || or && cannot bypass an error
rule. A solution may occur more than once.

Assume the inline form preserves its bytes and every dictionary string
is longer than the inline capacity. The dictionary key is opaque. There
is no requirement to fetch the bytes to compute EBV. The results apply to
filters composed of these operations, not to other SPARQL expressions,
the UTF-8 decoder, the query optimizer, the Rust code, or physical data
corruption.
-/
namespace Garden.StringFilter

abbrev Bytes := List UInt8

inductive Slot where
  | inline (bytes : Bytes)
  | external (key : Nat)

def pack (cap : Nat) (key : Bytes → Nat) (s : Bytes) : Slot :=
  if s.length ≤ cap then .inline s else .external (key s)

def truth : Slot → Bool
  | .inline xs => !xs.isEmpty
  | .external _ => true

theorem string_ebv (cap : Nat) (key : Bytes → Nat) (s : Bytes) :
    truth (pack cap key s) = !s.isEmpty := by
  cases s with
  | nil => simp [pack, truth]
  | cons x xs =>
    unfold pack
    split <;> rfl

theorem independent (a b : Nat) (f g : Bytes → Nat) (s : Bytes) :
    truth (pack a f s) = truth (pack b g s) := by
  rw [string_ebv, string_ebv]

-- None represents a SPARQL expression error. In particular false && error
-- and true || error have definite results, in either order.
abbrev Result := Option Bool
abbrev Row := Nat → Option Bytes

def both : Result → Result → Result
  | some false, _ | _, some false => some false
  | some true, some true => some true
  | _, _ => none

def either : Result → Result → Result
  | some true, _ | _, some true => some true
  | some false, some false => some false
  | _, _ => none

inductive Expr where
  | atom (column : Nat)
  | literal (b : Result)
  | neg (e : Expr)
  | conj (a b : Expr)
  | disj (a b : Expr)

def eval (read : Bytes → Bool) (row : Row) : Expr → Result
  | .atom i => (row i).map read
  | .literal b => b
  | .neg e => (eval read row e).map Bool.not
  | .conj a b => both (eval read row a) (eval read row b)
  | .disj a b => either (eval read row a) (eval read row b)

def keep (read : Bytes → Bool) (expr : Expr) (rows : List Row) : List Row :=
  rows.filter fun row => eval read row expr == some true

theorem exact_selection (cap : Nat) (key : Bytes → Nat) (e : Expr) (rows : List Row) :
    keep (truth ∘ pack cap key) e rows = keep (fun s => !s.isEmpty) e rows := by
  have h : truth ∘ pack cap key = (fun s => !s.isEmpty) := funext (string_ebv cap key)
  rw [h]

-- Regression witness. A 16-byte value at a 15-byte cut must still rescue
-- an unbound operand of a disjunction.
def old : Slot → Bool
  | .inline xs => !xs.isEmpty
  | .external _ => false

theorem counterexample :
    let row : Row := fun i => if i = 1 then some (List.replicate 16 65) else none
    let e := Expr.disj (.atom 0) (.atom 1)
    let encode := pack 15 (fun _ => 0)
    eval (old ∘ encode) row e = none ∧ eval (truth ∘ encode) row e = some true := by
  decide

#print axioms string_ebv
#print axioms independent
#print axioms exact_selection
#print axioms counterexample

end Garden.StringFilter
