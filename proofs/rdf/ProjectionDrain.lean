import Std

/-!
# The workspace projection worker during cell shutdown

Consider a failed projection attempt which would otherwise retry. Before
abandoning an unqueued retry inspect the stopping flag of the *same*
journaled plane. No read of a process-wide "busy" flag is sufficient.
Assume stop is irreversible during this plane's lifetime, the pre-effect
gate rejects every new flush after stop, a queued operation owns its own
retry, and the executor's queued bit is accurate on return. The room is
authoritative. Its projection is derived. Recovery receives the checked
base of this same generation and the ordered, durable suffix after it.
The recovered room is projected on a successful read fence or attach.

These are conditional properties of the decision, progress and replay.
They do not verify the executor, observer ordering, the stop deadline,
the storage implementation, delivery of unconfirmed edits or Yjs itself.
-/
namespace Garden.ProjectionDrain

inductive Plane where
  | absent | live | stopping
  deriving DecidableEq

inductive Action where
  | executor | retry | deferToRecovery
  deriving DecidableEq

def decide (plane : Plane) (queued : Bool) : Action :=
  if queued then .executor
  else if plane = .stopping then .deferToRecovery
  else .retry

theorem keep_queued (p : Plane) : decide p true = .executor := by
  simp [decide]

theorem release_only_closed (p : Plane) (q : Bool) :
    decide p q = .deferToRecovery ↔ p = .stopping ∧ q = false := by
  cases p <;> cases q <;> simp [decide]

theorem retry_live (p : Plane) (h : p ≠ .stopping) :
    decide p false = .retry := by simp [decide, h]

-- While this plane lives, it cannot be rebound after stop. A wait for
-- later admission can therefore never make this flush succeed.
inductive Later : Plane → Plane → Prop where
  | same (p) : Later p p
  | signal : Later .live .stopping
  | trans {a b c} : Later a b → Later b c → Later a c

theorem irreversible {p q : Plane} (h : Later p q) (hp : p = .stopping) :
    q = .stopping := by
  induction h with
  | same => exact hp
  | signal => contradiction
  | trans _ _ first second => exact second (first hp)

theorem no_missed_retry {p q : Plane} {queued : Bool}
    (d : decide p queued = .deferToRecovery) (h : Later p q) :
    q = .stopping ∧ queued = false := by
  obtain ⟨hp, hq⟩ := (release_only_closed _ _).mp d
  exact ⟨irreversible h hp, hq⟩

-- One observation per pending worker. A worker can leave work for its
-- executor. Such work still counts there. No new retry holds the drain
-- lease after a failed attempt on a stopping plane.
def retains (p : Plane) (pending : List Bool) :=
  pending.filter (fun q => decide p q == .retry)

theorem no_stuck_retries (pending : List Bool) :
    retains .stopping pending = [] := by
  induction pending with
  | nil => rfl
  | cons q qs ih =>
    unfold retains at *
    cases q <;> simp [decide] at ih ⊢ <;> exact ih

variable {Doc Edit View : Type} (applyEdit : Doc → Edit → Doc)
  (project : Doc → View)

-- An attempted flush cannot advance the derived watermark on refusal.
-- Represent the saved history by a checkpoint and the tail at shutdown.
structure Image (D E V : Type) where
  base : D
  journal : List E
  previous : V
  dirty : Bool

def rehydrate (x : Image Doc Edit View) := x.journal.foldl applyEdit x.base

def defer (x : Image Doc Edit View) : Image Doc Edit View := { x with dirty := true }

theorem no_false_receipt (x : Image Doc Edit View) :
    (defer x).previous = x.previous ∧ (defer x).dirty = true ∧
    rehydrate applyEdit (defer x) = rehydrate applyEdit x := by
  exact ⟨rfl, rfl, rfl⟩

theorem checkpoint_independent (base : Doc) (before after : List Edit)
    (stale : View) (dirty : Bool) :
    let image := Image.mk (before.foldl applyEdit base) after stale dirty
    project (rehydrate applyEdit (defer image)) =
      project ((before ++ after).foldl applyEdit base) := by
  simp [rehydrate, defer, List.foldl_append]

-- Include a final edit admitted before shutdown and delivered during
-- drain. Even when the new display equals the old, recover from the room.
theorem in_flight_preserved (x : Image Doc Edit View) (tail : List Edit) :
    project (rehydrate applyEdit { defer x with journal := x.journal ++ tail }) =
      project (tail.foldl applyEdit (rehydrate applyEdit x)) := by
  simp [defer, rehydrate, List.foldl_append]

#print axioms keep_queued
#print axioms release_only_closed
#print axioms retry_live
#print axioms irreversible
#print axioms no_missed_retry
#print axioms no_stuck_retries
#print axioms no_false_receipt
#print axioms checkpoint_independent
#print axioms in_flight_preserved

end Garden.ProjectionDrain
