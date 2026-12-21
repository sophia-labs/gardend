import Std

/-!
Guard for a fresh term index. The comparison at admission is RDF term
equality, including datatype, language, direction and spelling. It need
not coincide with any SPARQL value comparison.

Parameterize over both the candidate encoder and the real decoder. The
fallback constructor models lossless dictionary storage, conditional on
an exact dictionary, distinct tags and faithful retrieval. No theorem
reconstructs a term that was normalized before it reached this guard.
This is silent about persistent databases or compatibility across index
formats. Expression evaluation is modeled only at the point where it
chooses between inspecting a term and computing a value.
-/
namespace Garden.LexicalIndex

inductive Key (Term Inline : Type) where
  | packed (code : Inline)
  | explicitTerm (term : Term)
  deriving DecidableEq

variable {T C : Type}

def read (decode : C → Option T) : Key T C → Option T
  | .packed code => decode code
  | .explicitTerm t => some t

variable (encode : T → Option C) (decode : C → Option T)
variable [DecidableEq T]

def key (t : T) : Key T C :=
  match encode t with
  | some c => if decode c = some t then .packed c else .explicitTerm t
  | none => .explicitTerm t

theorem exact (t : T) : read decode (key encode decode t) = some t := by
  unfold key
  split
  · split
    · exact ‹decode _ = some t›
    · rfl
  · rfl

theorem compact_when_exact {t : T} {c : C}
    (enc : encode t = some c) (dec : decode c = some t) :
    key encode decode t = .packed c := by
  simp [key, enc, dec]

theorem preserve_failed_decode {t : T} {c : C}
    (enc : encode t = some c) (dec : decode c = none) :
    key encode decode t = .explicitTerm t := by
  simp [key, enc, dec]

theorem preserve_different_spelling {t u : T} {c : C}
    (enc : encode t = some c) (dec : decode c = some u) (ne : u ≠ t) :
    key encode decode t = .explicitTerm t := by
  simp [key, enc, dec, ne]

theorem same_key {a b : T} :
    key encode decode a = key encode decode b ↔ a = b := by
  constructor
  · intro h
    have hr := congrArg (read decode) h
    simpa only [exact, Option.some.injEq] using hr
  · intro h
    rw [h]

theorem distinct_terms {a b : T} (ne : a ≠ b) :
    key encode decode a ≠ key encode decode b := by
  exact fun h => ne ((same_key encode decode).mp h)

theorem member (xs : List T) (t : T) :
    key encode decode t ∈ xs.map (key encode decode) ↔ t ∈ xs := by
  simp only [List.mem_map, same_key]
  simp

theorem lookup_identity [DecidableEq C] (xs : List T) (t : T) :
    xs.filter (fun x => decide (key encode decode x = key encode decode t)) =
      xs.filter (fun x => decide (x = t)) := by
  simp only [same_key]

theorem inspect_terms {V : Type} (inspect : T → V) (xs : List T) :
    (xs.map (key encode decode)).filterMap (fun k => (read decode k).map inspect) =
      xs.map inspect := by
  induction xs with
  | nil => rfl
  | cons x xs ih => simp [exact, ih]

/-- Take multiplicity seriously. Distinct keys may compare equal as
values and both observations must survive a value filter. -/
theorem value_filter (matchesValue : T → Bool) (xs : List T) :
    xs.filter (fun x => ((read decode (key encode decode x)).map matchesValue).getD false) =
      xs.filter matchesValue := by
  simp only [exact, Option.map_some, Option.getD_some]


/-- A successful MIN, MAX or SAMPLE on a list of bound terms keeps a
witness. The comparison may be partial and several input terms can
denote the same value. Ties keep the earlier witness. -/
def choose (better : T → T → Bool) (first : T) (xs : List T) : T :=
  xs.foldl (fun best next => if better next best then next else best) first

omit [DecidableEq T] in
theorem choice_is_input (better : T → T → Bool) (first : T) (xs : List T) :
    choose better first xs ∈ first :: xs := by
  unfold choose
  induction xs generalizing first with
  | nil => simp
  | cons x xs ih =>
    rw [List.foldl_cons]
    by_cases h : better x first = true
    · simp only [ite_eq_left h]
      exact List.mem_cons_of_mem _ (ih x)
    · simp only [ite_eq_right h]
      rcases List.mem_cons.mp (ih first) with r | r
      · exact List.mem_cons.mpr (.inl r)
      · exact List.mem_cons.mpr (.inr (List.mem_cons.mpr (.inr r)))

theorem retain_witness (better : T → T → Bool) (first : T) (xs : List T) :
    ∃ t ∈ first :: xs, read decode (key encode decode (choose better first xs)) = some t :=
  ⟨_, choice_is_input better first xs, exact encode decode _⟩

/-- Selecting a concrete key while comparing values agrees step for
step with comparing those values on the source sequence. -/
def onKeys (better : T → T → Bool) (decodeKey : C → Option T)
    (a b : Key T C) : Bool :=
  match read decodeKey a, read decodeKey b with
  | some x, some y => better x y
  | _, _ => false

theorem choose_keys (better : T → T → Bool) (first : T) (xs : List T) :
    choose (onKeys better decode) (key encode decode first) (xs.map (key encode decode)) =
      key encode decode (choose better first xs) := by
  unfold choose
  induction xs generalizing first with
  | nil => rfl
  | cons x xs ih =>
    simp only [List.map_cons, List.foldl_cons]
    have h : onKeys better decode (key encode decode x) (key encode decode first) =
        better x first := by simp [onKeys, exact]
    rw [h]
    split <;> apply ih

/-- For a streaming DISTINCT, seen lists suffice. A real implementation
can use any set satisfying the membership contract. -/
def fresh [DecidableEq T] (prior : List T) : List T → List T
  | [] => []
  | x :: xs => if x ∈ prior then fresh prior xs
               else x :: fresh (x :: prior) xs

theorem distinct_before_coercion [DecidableEq C] (prior xs : List T) :
    fresh (prior.map (key encode decode)) (xs.map (key encode decode)) =
      (fresh prior xs).map (key encode decode) := by
  induction xs generalizing prior with
  | nil => simp [fresh]
  | cons x xs ih =>
    simp only [List.map_cons, fresh, member]
    split
    · apply ih
    · simp only [List.map_cons]
      rw [← List.map_cons]
      rw [ih]

theorem distinct_values {V : Type} [DecidableEq C] (value : T → V) (xs : List T) :
    (fresh [] (xs.map (key encode decode))).filterMap (fun k => (read decode k).map value) =
      (fresh [] xs).map value := by
  have h := distinct_before_coercion encode decode [] xs
  rw [List.map_nil] at h
  rw [h, inspect_terms]

#print axioms choice_is_input
#print axioms retain_witness
#print axioms choose_keys
#print axioms distinct_before_coercion
#print axioms distinct_values

-- A compact integer with a one-digit decoder. The source sequence
-- [0,1] and [1] both denote one, with different lexical forms.
def sampleEncode (digits : List Nat) : Option Nat :=
  some (digits.foldl (fun n d => 10 * n + d) 0)

def sampleDecode (i : Nat) : Option (List Nat) :=
  if i < 10 then some [i] else none

theorem witness :
    sampleEncode [0, 1] = sampleEncode [1] ∧
    key sampleEncode sampleDecode [0, 1] ≠ key sampleEncode sampleDecode [1] ∧
    key sampleEncode sampleDecode [1] = .packed 1 := by
  decide

#print axioms exact
#print axioms compact_when_exact
#print axioms preserve_failed_decode
#print axioms preserve_different_spelling
#print axioms same_key
#print axioms distinct_terms
#print axioms member
#print axioms lookup_identity
#print axioms inspect_terms
#print axioms value_filter
#print axioms witness

end Garden.LexicalIndex
