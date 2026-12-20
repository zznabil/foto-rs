def edgeWidth (viewport button : Nat) : Nat := min button (viewport / 2)
def rightEdge (viewport button : Nat) : Nat := viewport - edgeWidth viewport button

theorem edge_hit_targets_disjoint (viewport button : Nat) :
    edgeWidth viewport button ≤ rightEdge viewport button := by
  unfold rightEdge edgeWidth
  have h : min button (viewport / 2) ≤ viewport / 2 := Nat.min_le_right ..
  omega

def centerOffset (viewport button : Nat) : Nat := (viewport - min viewport button) / 2

theorem edge_hit_target_vertically_inside (viewport button : Nat) :
    centerOffset viewport button + min viewport button ≤ viewport := by
  unfold centerOffset
  have h : min viewport button ≤ viewport := Nat.min_le_left ..
  omega

inductive Action where
  | state | navigate | viewport | playback | hdr | exit
  deriving DecidableEq

-- Only an opt-in process with an inherited endpoint can enqueue control work.
def authorized (optIn inherited : Bool) : Bool := optIn && inherited

theorem unopened_endpoint_has_no_dispatch (inherited : Bool) :
    authorized false inherited = false := by rfl

theorem missing_capability_has_no_dispatch (optIn : Bool) :
    authorized optIn false = false := by cases optIn <;> rfl

def commit (expected active : Nat) (current replacement : α) : α :=
  if expected = active then replacement else current

theorem stale_operation_cannot_commit (expected active : Nat) (current replacement : α)
    (stale : expected ≠ active) : commit expected active current replacement = current := by
  simp [commit, stale]
