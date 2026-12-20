inductive Route where
  | wic | svg | webp | heif | video
  deriving DecidableEq

-- The Rust catalog assigns exactly one route to each recognised extension.
-- Both the picker and folder discovery project the catalog's domain.
def discovered (entry : Option Route) : Bool := entry.isSome
def picked (entry : Option Route) : Bool := entry.isSome
def explicitOpen (entry : Option Route) : Route := entry.getD .wic

theorem visible_routes (entry : Option Route) :
    picked entry = discovered entry ∧ (∀ r, entry = some r → explicitOpen entry = r) := by
  constructor
  · rfl
  · intro r h
    simp [explicitOpen, h]

def svgBudget (bytes nodes depth width height : Nat) : Bool :=
  decide (bytes ≤ 1048576 ∧ nodes ≤ 4096 ∧ depth ≤ 8 ∧
    0 < width ∧ 0 < height ∧ width ≤ 2048 ∧ height ≤ 2048 ∧ width * height ≤ 4194304)

theorem accepted_svg_allocation (bytes nodes depth w h : Nat)
    (accepted : svgBudget bytes nodes depth w h = true) :
    bytes ≤ 1048576 ∧ nodes ≤ 4096 ∧ depth ≤ 8 ∧ w * h * 4 ≤ 16777216 := by
  simp only [svgBudget, decide_eq_true_eq] at accepted
  obtain ⟨hb, hn, hd, _, _, _, _, ha⟩ := accepted
  exact ⟨hb, hn, hd, by omega⟩

-- Rust charges each eligible, non-nested target before handing the document to usvg.
def charge (remaining cost : Nat) : Option Nat :=
  if cost ≤ remaining then some (remaining - cost) else none

theorem accepted_charge_conserves_budget (remaining cost next : Nat)
    (accepted : charge remaining cost = some next) : cost + next = remaining := by
  unfold charge at accepted
  split at accepted <;> simp_all
  omega

def publish (active completion : Nat) (current candidate : α) : α :=
  if active == completion then candidate else current

theorem stale_completion_keeps_current (active completion : Nat) (current candidate : α)
    (stale : completion < active) : publish active completion current candidate = current := by
  have diff : active ≠ completion := by omega
  simp [publish, diff]

theorem current_completion_publishes (active : Nat) (current candidate : α) :
    publish active active current candidate = candidate := by simp [publish]

def nextFrame (count frame : Nat) : Nat :=
  if frame + 1 < count then frame + 1 else 0

theorem next_frame_in_bounds (count frame : Nat) (positive : count > 0) :
    nextFrame count frame < count := by
  unfold nextFrame
  split <;> omega

theorem stale_timer_cannot_replace_current_frame (active retired frame next : Nat)
    (notReused : retired < active) : publish active retired frame next = frame :=
  stale_completion_keeps_current active retired frame next notReused
