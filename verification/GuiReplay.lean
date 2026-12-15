-- Copyright 2026 Boxy (bboxy450) and contributors.
-- SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
-- Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
-- License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
-- Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
-- Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md

-- Transcript::reduce in src/frontends/gui/model.rs, within a session.
-- Project away telemetry (including duplicate_durable), time and ephemeral events.
-- The payload can include arbitrary GUI item and turn state.
def deliver {α : Type} (seq : Nat) (apply : α → α) (s : Nat × α) : Nat × α :=
  if seq ≤ s.1 then s else (seq, apply s.2)

theorem delayed_duplicate {α : Type} (first later : Nat) (h : first ≤ later)
    (f g : α → α) (s : Nat × α) :
    deliver first f (deliver later g s) = deliver later g s := by
  have bound : first ≤ (deliver later g s).1 := by
    unfold deliver
    split
    · exact Nat.le_trans h (by assumption)
    · exact h
  exact ite_eq_left bound

-- Broken control. Accepting equal sequence numbers can double an effect.
example : (if 1 < (1 : Nat) then 1 else 1 + 1) ≠ 1 := by decide
