//! Mid-thread interleaved `role:"system"` text: which occurrences the thread has been given.
//! An occurrence is one non-empty (trimmed) interleaved system entry in the ordered input,
//! identified by its text plus how many equal entries precede it, so equal text at two
//! positions is two occurrences. Occurrences folded into `baseInstructions` at `thread/start`
//! count as delivered (`reset_to`); later ones are queued by `observe` and leave only when a
//! frame carrying them is sent (`take`). The joined `interleaved_text` is never searched.

use crate::protocol::text_of;
use crate::request::Message;
use std::collections::HashSet;

/// Opens and closes the text a frame carries, so the model reads it as harness context.
pub const WRAP_OPEN: &str = "<harness-context>";
pub const WRAP_CLOSE: &str = "</harness-context>";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Occ {
    pub text: String,
    /// How many equal entries precede this one in the ordered input.
    pub nth: usize,
}

/// The interleaved system occurrences of the ordered messages (same filter as
/// `protocol::interleaved_system_text`).
pub fn occurrences(msgs: &[Message]) -> Vec<Occ> {
    let texts = msgs
        .iter()
        .filter(|m| m.role() == Some("system"))
        .map(|m| text_of(m.content.as_ref()).trim().to_string())
        .filter(|s| !s.is_empty());
    number(texts)
}

fn number(texts: impl IntoIterator<Item = String>) -> Vec<Occ> {
    let mut seen: Vec<(String, usize)> = Vec::new();
    texts
        .into_iter()
        .map(|text| match seen.iter_mut().find(|(t, _)| *t == text) {
            Some((_, n)) => {
                *n += 1;
                Occ { text, nth: *n }
            }
            None => {
                seen.push((text.clone(), 0));
                Occ { text, nth: 0 }
            }
        })
        .collect()
}

/// The text a frame carries for these occurrences.
pub fn wrapped(occs: &[Occ]) -> String {
    let body: Vec<&str> = occs.iter().map(|o| o.text.as_str()).collect();
    format!("{WRAP_OPEN}\n{}\n{WRAP_CLOSE}", body.join("\n\n"))
}

#[derive(Debug, Default)]
pub struct SysTracker {
    delivered: HashSet<Occ>,
    queued: Vec<Occ>,
}

impl SysTracker {
    /// A new thread starts with every occurrence of its transcript folded into
    /// `baseInstructions`: all delivered, nothing queued.
    pub fn reset_to(&mut self, occs: &[Occ]) {
        self.delivered = occs.iter().cloned().collect();
        self.queued.clear();
    }

    /// Queues the occurrences neither delivered nor already queued, in input order.
    pub fn observe(&mut self, occs: &[Occ]) {
        for o in occs {
            if !self.delivered.contains(o) && !self.queued.contains(o) {
                self.queued.push(o.clone());
            }
        }
    }

    /// The queued occurrences, marked delivered: call only where the frame is sent.
    pub fn take(&mut self) -> Vec<Occ> {
        let out = std::mem::take(&mut self.queued);
        self.delivered.extend(out.iter().cloned());
        out
    }

    pub fn has_queued(&self) -> bool {
        !self.queued.is_empty()
    }

    /// The queued occurrences, still undelivered.
    pub fn peek(&self) -> &[Occ] {
        &self.queued
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn occs(ts: &[&str]) -> Vec<Occ> {
        number(ts.iter().map(|s| s.to_string()))
    }

    #[test]
    fn a_repeat_is_not_redelivered() {
        let mut t = SysTracker::default();
        t.reset_to(&occs(&["a"]));
        t.observe(&occs(&["a", "b"]));
        assert_eq!(t.take(), occs(&["a", "b"])[1..]);
        t.observe(&occs(&["a", "b"]));
        assert!(!t.has_queued());
        assert!(t.take().is_empty());
    }

    #[test]
    fn equal_text_at_two_positions_is_two_occurrences() {
        let mut t = SysTracker::default();
        t.reset_to(&occs(&["x"]));
        t.observe(&occs(&["x", "x"]));
        let got = t.take();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].nth, 1);
        t.observe(&occs(&["x", "x", "x"]));
        assert_eq!(t.take().len(), 1);
    }

    #[test]
    fn queued_is_not_requeued_and_marks_only_on_take() {
        let mut t = SysTracker::default();
        t.observe(&occs(&["a"]));
        t.observe(&occs(&["a"]));
        assert_eq!(t.queued.len(), 1);
        assert!(t.delivered.is_empty());
        assert_eq!(t.take().len(), 1);
        assert!(t.take().is_empty());
    }

    #[test]
    fn rewind_recomputes_from_the_new_transcript() {
        let mut t = SysTracker::default();
        t.reset_to(&occs(&["a", "b"]));
        t.observe(&occs(&["a", "b", "c"]));
        assert_eq!(t.take(), occs(&["a", "b", "c"])[2..]);
        // rewound: the new thread folds only "a"; "b" and "c" are new again, and a
        // pre-rewind queue is dropped.
        t.observe(&occs(&["a", "b", "c", "d"]));
        t.reset_to(&occs(&["a"]));
        assert!(!t.has_queued());
        t.observe(&occs(&["a", "b"]));
        assert_eq!(t.take(), occs(&["a", "b"])[1..]);
    }

    #[test]
    fn wrapper_is_stable() {
        assert_eq!(
            wrapped(&occs(&["a", "b"])),
            "<harness-context>\na\n\nb\n</harness-context>"
        );
    }
}
