import Std

/-!
# Hosted reads, leases and the idle clock

Every admitted request, including a marked poll, owns a guard through
response completion or cancellation. A verified foreground request moves
the clock at both ends. A refusal or a marked poll does neither. This
model assumes request identity and classification persist through the
response stream, time is monotonic, and a stop is serialized with request
admission. It models idle eligibility, not scheduling or forced drains.
-/
namespace Garden.CellIdle

structure Request where
  id : Nat
  verified : Bool
  background : Bool
  deriving DecidableEq

structure State where
  last : Nat
  live : List Request

def touch (t last : Nat) (r : Request) :=
  if r.verified && !r.background then t else last

def start (s : State) (t : Nat) (r : Request) : State :=
  ⟨touch t s.last r, r :: s.live⟩

def finish (s : State) (t : Nat) (r : Request) : State :=
  ⟨touch t s.last r, s.live.erase r⟩

def eligible (s : State) (now ttl : Nat) : Prop :=
  s.live = [] ∧ s.last + ttl ≤ now

theorem held (s : State) (r : Request) (t now ttl : Nat) :
    ¬ eligible (start s t r) now ttl := by
  simp [eligible, start]

theorem serving (s : State) (r : Request) (now ttl : Nat) (inFlight : r ∈ s.live) :
    ¬ eligible s now ttl := by
  intro sleep
  simp [sleep.1] at inFlight

theorem polling (s : State) (r : Request) (a b : Nat) (poll : r.background = true) :
    finish (start s a r) b r = s := by
  simp [start, finish, touch, poll]

theorem denied (s : State) (r : Request) (a b : Nat) (no : r.verified = false) :
    finish (start s a r) b r = s := by
  simp [start, finish, touch, no]

theorem foreground (s : State) (r : Request) (a b : Nat)
    (ok : r.verified = true) (fg : r.background = false) :
    (start s a r).last = a ∧ (finish (start s a r) b r).last = b := by
  simp [start, finish, touch, ok, fg]

-- An interleaving may contain other people's activity. Ignoring a poll's
-- completion must preserve that activity rather than restore an older clock.
def replay (last : Nat) (edges : List (Nat × Request)) : Nat :=
  edges.foldl (fun clock edge => touch edge.1 clock edge.2) last

theorem erase_polls (last : Nat) (edges : List (Nat × Request)) :
    replay last edges = replay last (edges.filter fun e => !e.2.background) := by
  induction edges generalizing last with
  | nil => rfl
  | cons edge rest ih =>
    by_cases poll : edge.2.background = true
    · simp [replay, touch, poll] at ih ⊢
      exact ih last
    · simp [replay, touch, poll] at ih ⊢
      exact ih _

theorem no_idle_extension (s : State) (r : Request) (a b now ttl : Nat)
    (poll : r.background = true) :
    eligible (finish (start s a r) b r) now ttl ↔ eligible s now ttl := by
  rw [polling s r a b poll]

#print axioms held
#print axioms serving
#print axioms polling
#print axioms denied
#print axioms foreground
#print axioms erase_polls
#print axioms no_idle_extension
end Garden.CellIdle
