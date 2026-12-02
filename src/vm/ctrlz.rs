//! Ctrl-Z undo, mirroring Emuera-EM's `Runtime/Utils/CtrlZ.cs`.
//!
//! The setting `Ctrl-Zで元に戻す機能を有効にする` ("Enable undo with
//! ctrl-z", default NO) gates the feature. When on, every completed input is
//! recorded from the moment the game starts, together with the initial RNG
//! state. Pressing Ctrl-Z restores the initial RNG state, goes back to the
//! title screen, and replays every recorded input except the last one, so
//! the last choice is undone. Repeated Ctrl-Z during the rewind goes back
//! one input further.
//!
//! Deviations from Emuera-EM:
//! - Replays from game start instead of save slots, so title-screen inputs
//!   work even before any save exists.
//! - On undo, reverts all save slots that existed at the last load back to
//!   their load-time bytes, so saves made during the generation don't leak
//!   into the replay.

use std::collections::VecDeque;
use std::path::PathBuf;

use crate::frontend::InputEntry;

/// A snapshot of save-state taken when a load succeeds.
pub(crate) struct LoadPoint {
    /// The slot that was loaded.
    pub(crate) slot: i64,
    /// SFMT state at load time.
    pub(crate) rng: [u64; 625],
    /// Number of inputs recorded before this load (generation start).
    pub(crate) input_base: usize,
    /// Every save file's bytes at load time, keyed by slot number.
    pub(crate) slot_states: Vec<(i64, Vec<u8>)>,
    /// All save-file paths that existed at load time.
    pub(crate) existing_paths: Vec<PathBuf>,
}

/// Emuera-EM's ctrl-z undo state.
pub struct CtrlZ {
    /// The setting is on.
    pub enabled: bool,
    /// SFMT state snapshotted at game start.
    pub initial_rng_state: [u64; 625],
    /// Completed inputs since the game started, oldest first. The master
    /// list: each undo pops its last element (the input being undone).
    pub inputs: Vec<InputEntry>,
    /// Load points, one per successful load. The last one governs the
    /// current generation.
    pub load_points: Vec<LoadPoint>,
    /// A rewind is underway: inputs are not recorded, and a repeated undo
    /// goes back one input further.
    pub rewind_in_progress: bool,
    /// Inputs being replayed during a rewind (a clone of `inputs`), fed to
    /// `raw_input` instead of prompting the frontend.
    pub replay: VecDeque<InputEntry>,
    /// While true, `raw_input` returns the next element of `replay` instead
    /// of prompting. Stays true until the last replayed input has been
    /// handed out, so it isn't re-recorded.
    pub replaying: bool,
    /// Value to pre-fill in the frontend's input box when reverting to an
    /// earlier input point via the history UI (set by `ctrl_z_revert`,
    /// consumed before the next `fe.input`).
    pub pending_input: Option<String>,
}

impl CtrlZ {
    pub fn new(enabled: bool, initial_rng_state: [u64; 625]) -> Self {
        Self {
            enabled,
            initial_rng_state,
            inputs: Vec::new(),
            load_points: Vec::new(),
            rewind_in_progress: false,
            replay: VecDeque::new(),
            replaying: false,
            pending_input: None,
        }
    }

    /// Record one completed input (the value stored as RESULT / RESULTS)
    /// together with the text shown in the history UI.
    pub fn record(&mut self, value: &str, label: &str) {
        if self.enabled && !self.rewind_in_progress && !self.replaying {
            self.inputs.push(InputEntry { value: value.to_string(), label: label.to_string() });
        }
    }

    /// Register a successful load as a new generation.
    pub fn on_load(&mut self, slot: i64, rng: [u64; 625], slot_states: Vec<(i64, Vec<u8>)>, existing_paths: Vec<PathBuf>) {
        if self.enabled && !self.rewind_in_progress {
            self.load_points.push(LoadPoint { slot, rng, input_base: self.inputs.len(), slot_states, existing_paths });
        }
    }

    /// Returns the input count at the start of the current generation, or
    /// `0` if no load has happened yet.
    pub fn generation_base(&self) -> usize {
        self.load_points.last().map_or(0, |lp| lp.input_base)
    }

    /// Returns a reference to the current generation's load point, if any.
    pub fn current_load_point(&self) -> Option<&LoadPoint> {
        self.load_points.last()
    }

    /// Prepare a rewind: the last input (the one being undone) is removed
    /// from `inputs`, and a replayable copy of the rest is made. Returns
    /// whether there is anything to rewind to.
    #[allow(dead_code)]
    pub fn begin_rewind(&mut self) -> bool {
        self.rewind_n(1) > 0
    }

    /// Rewind by `n` inputs: pop the last `n` from `inputs` and replay the rest.
    /// Returns how many were actually reverted (may be less than `n` if there
    /// aren't enough inputs recorded).
    pub fn rewind_n(&mut self, n: usize) -> usize {
        if !self.enabled {
            return 0;
        }
        let mut popped = 0;
        while popped < n && !self.inputs.is_empty() {
            self.inputs.pop();
            popped += 1;
        }
        if popped == 0 {
            return 0;
        }
        self.rewind_in_progress = true;
        self.replay = self.inputs.iter().cloned().collect();
        self.replaying = true;
        popped
    }

    /// Hand out the next replayed input value, or `None` when the replay is
    /// exhausted (normal prompting resumes on the *next* request, so the
    /// last replayed input is handed out while `replaying` is still true and
    /// isn't re-recorded).
    pub fn next_replay(&mut self) -> Option<String> {
        match self.replay.pop_front() {
            Some(entry) => Some(entry.value),
            None => {
                self.replaying = false;
                self.rewind_in_progress = false;
                None
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn record_stores_when_enabled() {
        let mut c = CtrlZ::new(true, [0; 625]);
        c.record("3", "3");
        c.record("hello", "hello");
        assert_eq!(c.inputs, vec![InputEntry { value: "3".into(), label: "3".into() }, InputEntry { value: "hello".into(), label: "hello".into() }]);
    }

    #[test]
    fn record_skips_when_disabled() {
        let mut c = CtrlZ::new(false, [0; 625]);
        c.record("3", "3");
        assert!(c.inputs.is_empty());
    }

    #[test]
    fn record_skips_during_rewind() {
        let mut c = CtrlZ::new(true, [0; 625]);
        c.record("a", "a");
        c.record("b", "b");
        assert!(c.begin_rewind());
        c.record("c", "c"); // must not be stored while rewinding
        assert_eq!(c.inputs, vec![InputEntry { value: "a".into(), label: "a".into() }]);
    }

    #[test]
    fn begin_rewind_needs_an_input() {
        let mut c = CtrlZ::new(true, [0; 625]);
        assert!(!c.begin_rewind()); // no inputs yet
        c.record("x", "x");
        assert!(c.begin_rewind());
    }

    #[test]
    fn rewind_pops_last_input_and_replays_rest() {
        let mut c = CtrlZ::new(true, [0; 625]);
        c.record("1", "1");
        c.record("2", "2");
        c.record("3", "3");
        assert!(c.begin_rewind()); // undo "3", replay ["1", "2"]
        assert_eq!(c.inputs, vec![InputEntry { value: "1".into(), label: "1".into() }, InputEntry { value: "2".into(), label: "2".into() }]);
        assert_eq!(c.next_replay(), Some("1".to_string()));
        assert_eq!(c.next_replay(), Some("2".to_string()));
        assert_eq!(c.next_replay(), None);
        assert!(!c.replaying);
        assert!(!c.rewind_in_progress);
    }

    #[test]
    fn repeated_rewind_goes_back_further() {
        let mut c = CtrlZ::new(true, [0; 625]);
        c.record("1", "1");
        c.record("2", "2");
        c.record("3", "3");
        assert!(c.begin_rewind()); // replay ["1", "2"]
        assert!(c.begin_rewind()); // undo "2", replay ["1"]
        assert_eq!(c.inputs, vec![InputEntry { value: "1".into(), label: "1".into() }]);
        assert_eq!(c.next_replay(), Some("1".to_string()));
        assert_eq!(c.next_replay(), None);
    }

    #[test]
    fn generation_base_without_loads() {
        let mut c = CtrlZ::new(true, [0; 625]);
        assert_eq!(c.generation_base(), 0);
        c.record("x", "x");
        assert_eq!(c.generation_base(), 0);
    }

    #[test]
    fn generation_base_after_load() {
        let mut c = CtrlZ::new(true, [0; 625]);
        c.record("before", "before");
        c.on_load(1, [0; 625], Vec::new(), Vec::new());
        assert_eq!(c.generation_base(), 1);
        c.record("after", "after");
        assert_eq!(c.generation_base(), 1);
    }

    #[test]
    fn current_load_point_after_load() {
        let mut c = CtrlZ::new(true, [0; 625]);
        assert!(c.current_load_point().is_none());
        c.on_load(7, [9; 625], Vec::new(), Vec::new());
        let lp = c.current_load_point().unwrap();
        assert_eq!(lp.slot, 7);
        assert_eq!(lp.input_base, 0);
    }

    #[test]
    fn on_load_during_rewind_is_noop() {
        let mut c = CtrlZ::new(true, [0; 625]);
        c.record("x", "x");
        assert!(c.begin_rewind());
        c.on_load(1, [9; 625], Vec::new(), Vec::new()); // must not push during rewind
        assert_eq!(c.load_points.len(), 0);
    }
}
