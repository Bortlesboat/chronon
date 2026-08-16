#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionCommand {
    Resume,
    Pause,
    Snapshot,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ControlTransition {
    Resumed,
    AlreadyRunning,
    Paused,
    AlreadyPaused,
    SnapshotReserved(u32),
    SnapshotSequenceExhausted,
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

    pub(crate) fn apply(&mut self, command: SessionCommand) -> ControlTransition {
        match command {
            SessionCommand::Resume if self.collection_enabled => ControlTransition::AlreadyRunning,
            SessionCommand::Resume => {
                self.collection_enabled = true;
                ControlTransition::Resumed
            }
            SessionCommand::Pause if !self.collection_enabled => ControlTransition::AlreadyPaused,
            SessionCommand::Pause => {
                self.collection_enabled = false;
                ControlTransition::Paused
            }
            SessionCommand::Snapshot => match self.snapshot_sequence.checked_add(1) {
                Some(sequence) => {
                    self.snapshot_sequence = sequence;
                    ControlTransition::SnapshotReserved(sequence)
                }
                None => ControlTransition::SnapshotSequenceExhausted,
            },
            SessionCommand::Stop => ControlTransition::Stop,
        }
    }

    pub(crate) fn reserve_snapshot_checked(&mut self) -> Option<u32> {
        let ControlTransition::SnapshotReserved(sequence) = self.apply(SessionCommand::Snapshot)
        else {
            return None;
        };
        Some(sequence)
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
