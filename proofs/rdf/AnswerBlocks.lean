import Std

/-!
# Reading one page of a single local answer

The byte witnesses are positions taken between solutions of a streaming
JSON writer. Assume a fixed header ending in the open bindings array, a
one-byte comma between blocks, and a fixed trailer. Every row includes
all its internal punctuation. No scan inside a UTF-8 value is needed.
The page builder checks these delimiters while draining a scratch buffer.
Assume a bounded decoder inverts the internal encoder on its own outputs.

The remaining iterator can fail even after a complete first page. At
capacity, count the rest without encoding it. A count that cannot fit
the actual counter is an error. We model only representable counts.
This is a model of byte addressing, row coverage and the final count.
It assumes a valid solution stream, sufficient memory for a page and
one immutable answer. It does not certify a parser or a query plan.
-/

namespace Garden.AnswerBlocks

abbrev Bytes := List UInt8

def extract (data : Bytes) (lo hi : Nat) : Bytes := (data.drop lo).take (hi - lo)

theorem span (a chunk rest : Bytes) :
    extract (a ++ chunk ++ rest) a.length (a.length + chunk.length) = chunk := by
  simp [extract, List.append_assoc]

def deliver (wire : Bytes) (header base skip stop : Nat) (trailer : Bytes) : Bytes :=
  wire.take header ++ extract wire (base + skip) stop ++ trailer

theorem first (h chunk rest t : Bytes) :
    deliver (h ++ chunk ++ rest) h.length h.length 0 (h.length + chunk.length) t =
      h ++ chunk ++ t := by
  unfold deliver
  rw [Nat.add_zero, span]
  simp [List.append_assoc]

theorem later (h prior chunk rest t : Bytes) (comma : UInt8) :
    deliver (h ++ prior ++ [comma] ++ chunk ++ rest)
      h.length (h.length + prior.length) 1
      (h.length + prior.length + 1 + chunk.length) t = h ++ chunk ++ t := by
  have mark : h.length + prior.length + 1 = (h ++ prior ++ [comma]).length := by simp [Nat.add_assoc]
  unfold deliver
  rw [mark, span]
  simp [List.append_assoc]

theorem first_survives (h chunk t tail₁ tail₂ : Bytes) :
    let get := fun endBytes => deliver (h ++ chunk ++ endBytes)
      h.length h.length 0 (h.length + chunk.length) t
    get tail₁ = get tail₂ := by
  simp only [first]

/-- Choose compression per page. The proof needs no assumption about the
    compression ratio. Even incompressible material can be stored. -/
def pack (encode : Bytes → Bytes) (data : Bytes) (enabled : Bool) : Bool × Bytes :=
  if enabled && (encode data).length < data.length then (true, encode data)
  else (false, data)

def unpack (decode : Bytes → Bytes) (stored : Bool × Bytes) : Bytes :=
  if stored.1 then decode stored.2 else stored.2

theorem lossless (encode decode : Bytes → Bytes)
    (inverse : ∀ b, decode (encode b) = b) (data : Bytes) (enabled : Bool) :
    unpack decode (pack encode data enabled) = data := by
  unfold pack
  split <;> simp [unpack, inverse]

theorem never_larger (encode : Bytes → Bytes) (data : Bytes) (enabled : Bool) :
    (pack encode data enabled).2.length ≤ data.length := by
  unfold pack
  split
  · rename_i h
    simp at h
    exact Nat.le_of_lt h.2
  · exact Nat.le_refl _

theorem return_to_page (encode decode : Bytes → Bytes)
    (inverse : ∀ b, decode (encode b) = b) (head data tailBytes : Bytes) (enable : Bool) :
    head ++ unpack decode (pack encode data enable) ++ tailBytes = head ++ data ++ tailBytes := by
  rw [lossless _ _ inverse]

/-- Byte, expansion and slot limits are independent. Admission of a new
    payload cannot require fewer encoded bytes than its first page. -/
structure Use where
  bytes : Nat
  expanded : Nat
  slots : Nat

def fits (used cap : Use) := used.bytes ≤ cap.bytes ∧ used.expanded ≤ cap.expanded ∧ used.slots ≤ cap.slots

def push (used : Use) (size plain : Nat) : Use :=
  ⟨used.bytes + size, used.expanded + plain, used.slots + 1⟩

theorem prefix_fits (used cap : Use) (size plain : Nat) (admitted : fits (push used size plain) cap) :
    fits used cap := by
  simp only [fits, push] at *
  omega

theorem overflow_persists (used cap : Use) (size plain : Nat) (blocked : ¬ fits used cap) :
    ¬ fits (push used size plain) cap :=
  fun h => blocked (prefix_fits _ _ _ _ h)

variable {α : Type}
def block (answer : List α) (n : Nat) := (answer.drop (n * 100)).take 100

theorem length_block (xs : List α) (n : Nat) :
    (block xs n).length = min 100 (xs.length - n * 100) := by
  simp [block]

theorem at_most_a_page (xs : List α) (n : Nat) :
    (block xs n).length ≤ 100 := by
  rw [length_block]
  exact Nat.min_le_left _ _

theorem join_blocks (xs : List α) (k : Nat) :
    ((List.range k).flatMap (block xs)) = xs.take (k * 100) := by
  induction k with
  | zero => simp
  | succ k ih =>
    rw [List.range_succ, List.flatMap_append, ih]
    simp [block, Nat.add_mul, List.take_add]

theorem full_answer (xs : List α) (k : Nat) (enough : xs.length ≤ k * 100) :
    ((List.range k).flatMap (block xs)) = xs := by
  rw [join_blocks, List.take_of_length_le enough]

def finish : Nat → List (Option α) → Option Nat
  | n, [] => some n
  | _, none :: _ => none
  | n, some _ :: xs => finish (n + 1) xs

theorem count_after_limit (firstCount : Nat) (unserialized : List α) :
    finish firstCount (unserialized.map some) = some (firstCount + unserialized.length) := by
  induction unserialized generalizing firstCount with
  | nil => simp [finish]
  | cons x xs ih =>
    simp only [List.map_cons, finish, ih, List.length_cons]
    congr 1
    omega

theorem late_error (n : Nat) (before after : List (Option α)) :
    finish n (before ++ none :: after) = none := by
  induction before generalizing n with
  | nil => simp [finish]
  | cons x xs ih =>
    cases x <;> simp [finish, ih]

#print axioms lossless
#print axioms never_larger
#print axioms return_to_page
#print axioms prefix_fits
#print axioms overflow_persists
#print axioms span
#print axioms first
#print axioms later
#print axioms first_survives
#print axioms length_block
#print axioms at_most_a_page
#print axioms join_blocks
#print axioms full_answer
#print axioms count_after_limit
#print axioms late_error
end Garden.AnswerBlocks
