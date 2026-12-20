import Std

/-!
# Owner-qualified RDF reads

At the Worker boundary the request has already passed authentication, ACL,
API key capability and generation preconditions. It carries a verified
address, separate from the caller's headers. The cell chooses the upstream
path and whether to mark an invocation as a private RDF read. At the engine
the lease and application scopes are separately checked before evaluation.

This model starts after parsing, credential validation and canonicalization.
Transport isolation, parsing, Worker routing and the lease verifier are
assumptions. The trace generator at the end exercises the actual cell rewrite
and key route classification at representatives of the boundary classes.
-/

namespace Garden.HostedRead

structure Cell where
  owner : String
  graph : String
  generation : Nat
  deriving DecidableEq, Repr

inductive Endpoint where
  | query | data
  deriving DecidableEq, Repr

def route (verb path : String) : Option Endpoint :=
  if path = "/sparql" ∧ (verb = "GET" ∨ verb = "HEAD" ∨ verb = "POST") then some .query
  else if path = "/rdf/data" ∧ (verb = "GET" ∨ verb = "HEAD") then some .data
  else none

structure Forward where
  address : Cell
  privateActor : Bool
  privateCredential : Bool
  proxy : Bool
  upgrade : Bool
  configured : Bool

structure Engine where
  bound : Cell
  verifiedLease : Bool
  privatePrincipal : Bool
  grants : Endpoint → Bool

/-- A marker supplied by a caller cannot authorize any route. Presence of
a marker after sanitization is represented by the outer Option. -/
def rewrite (a : Cell) (f : Forward) (verb path : String) (_supplied : Bool) :
    Option (Cell × Endpoint) :=
  if f.address = a ∧ f.privateActor ∧ f.privateCredential ∧ f.proxy ∧
      f.upgrade = false ∧ f.configured
  then (route verb path).map (a, ·) else none

def admit (e : Engine) (m : Option (Cell × Endpoint)) : Option (Cell × Endpoint) :=
  m.bind fun (addr, op) =>
    if addr = e.bound ∧ e.verifiedLease ∧ e.privatePrincipal ∧ e.grants op
    then some (e.bound, op) else none

theorem strips (a : Cell) (f : Forward) (v p : String) :
    rewrite a f v p true = rewrite a f v p false := rfl

theorem methods (v p : String) (op : Endpoint) (h : route v p = some op) :
    (op = .query ∧ p = "/sparql" ∧ (v = "GET" ∨ v = "HEAD" ∨ v = "POST")) ∨
    (op = .data ∧ p = "/rdf/data" ∧ (v = "GET" ∨ v = "HEAD")) := by
  unfold route at h
  split at h
  next ok => exact .inl ⟨(Option.some.inj h).symm, ok⟩
  split at h
  next ok => exact .inr ⟨(Option.some.inj h).symm, ok⟩
  next => contradiction

theorem exact (a c : Cell) (f : Forward) (e : Engine) (v p : String)
    (s : Bool) (op : Endpoint) :
    admit e (rewrite a f v p s) = some (c, op) ↔
    f.address = a ∧ a = e.bound ∧ c = a ∧ f.privateActor ∧ f.privateCredential ∧
    f.proxy ∧ f.upgrade = false ∧ f.configured ∧ e.verifiedLease ∧
    e.privatePrincipal ∧ e.grants op ∧ route v p = some op := by
  unfold rewrite
  split
  · cases route v p <;> simp [admit] <;> grind
  · simp [admit]
    grind

theorem no_alias (a c : Cell) (f : Forward) (e : Engine) (v p : String)
    (s : Bool) (op : Endpoint) (wrong : f.address.owner ≠ c.owner ∨
      f.address.graph ≠ c.graph ∨ f.address.generation ≠ c.generation) :
    admit e (rewrite a f v p s) ≠ some (c, op) := by
  intro h
  obtain ⟨fa, _, ca, _⟩ := (exact _ _ _ _ _ _ _ _).mp h
  simp [fa, ca] at wrong

theorem no_public (a c : Cell) (f : Forward) (e : Engine) (v p : String)
    (s : Bool) (op : Endpoint) (denied : ¬f.privateActor ∨ ¬f.privateCredential ∨
      ¬e.privatePrincipal) :
    admit e (rewrite a f v p s) ≠ some (c, op) := by
  rw [Ne, exact]
  grind

/-- Every RDF source selector stays inside the authorized snapshot. Two
worlds differing at all other addresses give the same answer. -/
def run {Store Names Result : Type} (world : Cell → Store)
    (read : Endpoint → Store → Names → Result) (sources : Names)
    (m : Option (Cell × Endpoint)) : Option Result :=
  m.map fun (c, op) => read op (world c) sources

theorem other_cells_irrelevant {Store Names Result : Type}
    (a : Cell) (f : Forward) (e : Engine) (v p : String) (s : Bool)
    (world world' : Cell → Store) (read : Endpoint → Store → Names → Result)
    (sources : Names) (same : world f.address = world' f.address) :
    run world read sources (admit e (rewrite a f v p s)) =
    run world' read sources (admit e (rewrite a f v p s)) := by
  cases h : admit e (rewrite a f v p s) with
  | none => rfl
  | some pair =>
    obtain ⟨c, op⟩ := pair
    obtain ⟨fa, _, ca, _⟩ := (exact _ _ _ _ _ _ _ _).mp h
    rw [fa] at same
    simp [run, ca, same]

#print axioms strips
#print axioms methods
#print axioms exact
#print axioms no_alias
#print axioms no_public
#print axioms other_cells_irrelevant

def variants (a : Cell) : List (String × Forward) :=
  let f : Forward := ⟨a, true, true, true, false, true⟩
  [("valid", f), ("owner", {f with address := {a with owner := "user:reader"}}),
   ("graph", {f with address := {a with graph := "other"}}),
   ("generation", {f with address := {a with generation := a.generation + 1}}),
   ("actor", {f with privateActor := false}), ("public", {f with privateCredential := false}),
   ("activate", {f with proxy := false}), ("socket", {f with upgrade := true}),
   ("origin", {f with configured := false})]

def kind : Option Endpoint → String
  | none => "-"
  | some .query => "sparql"
  | some .data => "data"

def traces : IO Unit := do
  let a : Cell := ⟨"user:collector", "editions", 12⟩
  for v in ["GET","HEAD","POST","PUT","PATCH","DELETE"] do
    for p in ["/sparql", "/rdf/data", "/sparql/", "/sparql/update", "/rdf/data/",
        "/api/rdf/editions/data", "/api/rdf/editions/sparql"] do
      for (variation, f) in variants a do
        let op := (rewrite a f v p true).map Prod.snd
        IO.println s!"case {v} {p} {variation} {kind (route v p)} {kind op}"

end Garden.HostedRead

def main : IO Unit := Garden.HostedRead.traces
