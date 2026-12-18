-- Copyright 2026 Boxy (bboxy450) and contributors.
-- SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
-- Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
-- License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
-- Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
-- Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md

-- The item half of Transcript::apply in src/frontends/gui/model.rs. A view is the
-- items in start order, each with the events it took. An event for an item the
-- view does not hold is dropped, which is why a cut must never split an item.
-- gateway::cut_before picks a cut no held item crosses; Transcript::prepend puts
-- the page's items first. Session, turn and context events are projected away:
-- the window keeps all of them (kept_before_tail).
inductive Ev where
  | start (item : Nat)
  | touch (item value : Nat)
  | other
  deriving DecidableEq

abbrev View := List (Nat × List Nat)

def keys (v : View) : List Nat := v.map Prod.fst

def itemOf : Ev → Option Nat
  | .start i => some i
  | .touch i _ => some i
  | .other => none

-- Proofs only: the pinned kernel carries no compiled code.
noncomputable def step (v : View) : Ev → View
  | .start i => if i ∈ keys v then v else v ++ [(i, [])]
  | .touch i x => v.map (fun p => if p.1 = i then (p.1, p.2 ++ [x]) else p)
  | .other => v

noncomputable def fold (log : List Ev) : View := log.foldl step []

-- The older part of a log and the newer part touch no common item.
def Disjoint (s : View) (post : List Ev) : Prop :=
  ∀ e, e ∈ post → ∀ j, itemOf e = some j → j ∉ keys s

theorem map_untouched (s : View) (i x : Nat) (h : i ∉ keys s) :
    s.map (fun p => if p.1 = i then (p.1, p.2 ++ [x]) else p) = s := by
  induction s with
  | nil => rfl
  | cons p rest ih =>
    simp only [keys, List.map_cons, List.mem_cons, not_or] at h
    have hp : p.1 ≠ i := fun e => h.1 e.symm
    simp only [List.map_cons, hp, ite_false]
    exact congrArg _ (ih h.2)

theorem step_append (s t : View) (e : Ev)
    (h : ∀ j, itemOf e = some j → j ∉ keys s) :
    step (s ++ t) e = s ++ step t e := by
  cases e with
  | start i =>
    have hi := h i rfl
    by_cases ht : i ∈ keys t
    · have : i ∈ keys (s ++ t) := by
        simp only [keys, List.map_append, List.mem_append]; exact Or.inr ht
      simp only [step, this, ht, ite_true]
    · have : i ∉ keys (s ++ t) := by
        simp only [keys, List.map_append, List.mem_append, not_or]
        exact ⟨hi, ht⟩
      simp only [step, this, ht, ite_false, List.append_assoc]
  | touch i x =>
    simp only [step, List.map_append]
    rw [map_untouched s i x (h i rfl)]
  | other => rfl

theorem foldl_append_disjoint (s : View) (post : List Ev) (h : Disjoint s post) :
    ∀ t, post.foldl step (s ++ t) = s ++ post.foldl step t := by
  induction post with
  | nil => intro t; rfl
  | cons e rest ih =>
    intro t
    simp only [List.foldl_cons]
    rw [step_append s t e (h e (List.mem_cons_self ..))]
    exact ih (fun e' he' => h e' (List.mem_cons_of_mem _ he')) (step t e)

-- A window from the cut onward, then the page before it, rebuild the whole view.
theorem window_after_page (pre post : List Ev) (h : Disjoint (fold pre) post) :
    fold (pre ++ post) = fold pre ++ fold post := by
  have := foldl_append_disjoint (fold pre) post h []
  simp only [List.append_nil] at this
  simp only [fold, List.foldl_append]
  exact this

-- Pages compose: three parts with no item crossing either cut.
theorem pages_compose (a b c : List Ev)
    (hab : Disjoint (fold a) b) (habc : Disjoint (fold (a ++ b)) c) :
    fold (a ++ b ++ c) = fold a ++ fold b ++ fold c := by
  rw [window_after_page (a ++ b) c habc, window_after_page a b hab]

-- Broken control: a cut between an item's start and its completion loses the
-- completion from the window.
theorem split_item_loses_its_completion :
    fold [.start 1, .touch 1 5] ≠ fold [.start 1] ++ fold [.touch 1 5] := by
  decide
