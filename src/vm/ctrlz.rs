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
//! This deviates from Emuera-EM's save-slot-based approach: replaying from
//! the initial state handles inputs made at the title screen (before any
//! save exists), which a save-rewind cannot.

use std::collections::VecDeque;

/// Emuera-EM's ctrl-z undo state.
pub struct CtrlZ {
    /// The setting is on.
    pub enabled: bool,
    /// SFMT state snapshotted at game start.
    pub initial_rng_state: [u64; 625],
    /// Completed inputs since the game started, oldest first. The master
    /// list: each undo pops its last element (the input being undone).
    pub inputs: Vec<String>,
    /// A rewind is underway: inputs are not recorded, and a repeated undo
    /// goes back one input further.
    pub rewind_in_progress: bool,
    /// Inputs being replayed during a rewind (a clone of `inputs`), fed to
    /// `raw_input` instead of prompting the frontend.
    pub replay: VecDeque<String>,
    /// While true, `raw_input` returns the next element of `replay` instead
    /// of prompting. Stays true until the last replayed input has been
    /// handed out, so it isn't re-recorded.
    pub replaying: bool,
}

impl CtrlZ {
    pub fn new(enabled: bool, initial_rng_state: [u64; 625]) -> Self {
        Self { enabled, initial_rng_state, inputs: Vec::new(), rewind_in_progress: false, replay: VecDeque::new(), replaying: false }
    }

    /// Record one completed input (the value stored as RESULT / RESULTS).
    pub fn record(&mut self, s: &str) {
        if self.enabled && !self.rewind_in_progress && !self.replaying {
            self.inputs.push(s.to_string());
        }
    }

    /// Prepare a rewind: the last input (the one being undone) is removed
    /// from `inputs`, and a replayable copy of the rest is made. Returns
    /// whether there is anything to rewind to.
    pub fn begin_rewind(&mut self) -> bool {
        if !self.enabled {
            return false;
        }
        if self.rewind_in_progress {
            // repeated undo during a rewind: go back one input further
            if self.inputs.is_empty() {
                return false;
            }
            self.inputs.pop();
        } else {
            if self.inputs.is_empty() {
                return false;
            }
            // the last input is the one being undone
            self.inputs.pop();
            self.rewind_in_progress = true;
        }
        self.replay = self.inputs.iter().cloned().collect();
        self.replaying = true;
        true
    }

    /// Hand out the next replayed input, or `None` when the replay is
    /// exhausted (normal prompting resumes on the *next* request, so the
    /// last replayed input is handed out while `replaying` is still true and
    /// isn't re-recorded).
    pub fn next_replay(&mut self) -> Option<String> {
        match self.replay.pop_front() {
            Some(s) => Some(s),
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
        c.record("3");
        c.record("hello");
        assert_eq!(c.inputs, vec!["3", "hello"]);
    }

    #[test]
    fn record_skips_when_disabled() {
        let mut c = CtrlZ::new(false, [0; 625]);
        c.record("3");
        assert!(c.inputs.is_empty());
    }

    #[test]
    fn record_skips_during_rewind() {
        let mut c = CtrlZ::new(true, [0; 625]);
        c.record("a");
        c.record("b");
        assert!(c.begin_rewind());
        c.record("c"); // must not be stored while rewinding
        assert_eq!(c.inputs, vec!["a"]);
    }

    #[test]
    fn begin_rewind_needs_an_input() {
        let mut c = CtrlZ::new(true, [0; 625]);
        assert!(!c.begin_rewind()); // no inputs yet
        c.record("x");
        assert!(c.begin_rewind());
    }

    #[test]
    fn rewind_pops_last_input_and_replays_rest() {
        let mut c = CtrlZ::new(true, [0; 625]);
        c.record("1");
        c.record("2");
        c.record("3");
        assert!(c.begin_rewind()); // undo "3", replay ["1", "2"]
        assert_eq!(c.inputs, vec!["1", "2"]);
        assert_eq!(c.next_replay(), Some("1".to_string()));
        assert_eq!(c.next_replay(), Some("2".to_string()));
        assert_eq!(c.next_replay(), None);
        assert!(!c.replaying);
        assert!(!c.rewind_in_progress);
    }

    #[test]
    fn repeated_rewind_goes_back_further() {
        let mut c = CtrlZ::new(true, [0; 625]);
        c.record("1");
        c.record("2");
        c.record("3");
        assert!(c.begin_rewind()); // replay ["1", "2"]
        assert!(c.begin_rewind()); // undo "2", replay ["1"]
        assert_eq!(c.inputs, vec!["1"]);
        assert_eq!(c.next_replay(), Some("1".to_string()));
        assert_eq!(c.next_replay(), None);
    }
}
