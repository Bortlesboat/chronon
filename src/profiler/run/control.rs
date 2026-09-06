#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionCommand {
    Resume,
    Pause,
    Snapshot,
    Stop,
}

pub(crate) struct SessionControl {
    collection_enabled: bool,
    snapshot_sequence: u32,
}

impl Default for SessionControl {
    fn default() -> Self {
        Self {
            collection_enabled: true,
            snapshot_sequence: 0,
        }
    }
}

impl SessionControl {
    #[must_use]
    pub(crate) fn collection_enabled(&self) -> bool {
        self.collection_enabled
    }

    pub(crate) fn resume(&mut self) -> bool {
        !std::mem::replace(&mut self.collection_enabled, true)
    }

    pub(crate) fn pause(&mut self) -> bool {
        std::mem::replace(&mut self.collection_enabled, false)
    }

    pub(crate) fn reserve_snapshot_checked(&mut self) -> Option<u32> {
        self.snapshot_sequence = self.snapshot_sequence.checked_add(1)?;
        Some(self.snapshot_sequence)
    }

    pub(crate) fn reserve_snapshot_unchecked(&mut self) -> u32 {
        self.snapshot_sequence += 1;
        self.snapshot_sequence
    }

    pub(crate) fn rollback_snapshot(&mut self, sequence: u32) {
        if self.snapshot_sequence == sequence {
            self.snapshot_sequence -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_and_resume_report_only_state_changes() {
        let mut control = SessionControl::default();
        assert!(control.collection_enabled());
        assert!(!control.resume());
        assert!(control.pause());
        assert!(!control.collection_enabled());
        assert!(!control.pause());
        assert!(control.resume());
        assert!(control.collection_enabled());
        assert!(!control.resume());
    }

    #[test]
    fn failed_snapshots_reuse_the_sequence() {
        let mut control = SessionControl::default();
        let sequence = control.reserve_snapshot_checked().unwrap();
        assert_eq!(sequence, 1);
        control.rollback_snapshot(sequence);
        assert_eq!(control.reserve_snapshot_checked(), Some(1));
        assert_eq!(control.reserve_snapshot_unchecked(), 2);
    }

    #[test]
    fn exhausted_sequence_cannot_be_reserved() {
        let mut control = SessionControl {
            snapshot_sequence: u32::MAX - 1,
            ..SessionControl::default()
        };
        assert_eq!(control.reserve_snapshot_checked(), Some(u32::MAX));
        assert_eq!(control.reserve_snapshot_checked(), None);
    }
}
