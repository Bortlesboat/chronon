//! Mutable pause and snapshot state for one profiling session.

use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Command accepted by the live session control channel.
pub enum SessionCommand {
    Resume,
    Pause,
    Snapshot,
    Stop,
}

/// Tracks collection state and allocates snapshot sequence numbers.
pub struct SessionControl {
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
    pub fn collection_enabled(&self) -> bool {
        self.collection_enabled
    }

    /// Enable collection and report whether the state changed.
    pub fn resume(&mut self) -> bool {
        !std::mem::replace(&mut self.collection_enabled, true)
    }

    /// Disable collection and report whether the state changed.
    pub fn pause(&mut self) -> bool {
        std::mem::replace(&mut self.collection_enabled, false)
    }

    /// Reserve the next sequence number, or return `None` at `u32::MAX`.
    pub fn reserve_snapshot_checked(&mut self) -> Option<u32> {
        self.snapshot_sequence = self.snapshot_sequence.checked_add(1)?;
        Some(self.snapshot_sequence)
    }

    pub fn reserve_snapshot_unchecked(&mut self) -> u32 {
        self.snapshot_sequence += 1;
        self.snapshot_sequence
    }

    /// Reuse the latest sequence number after snapshot preparation fails.
    pub fn rollback_snapshot(&mut self, sequence: u32) {
        if self.snapshot_sequence == sequence {
            self.snapshot_sequence -= 1;
        }
    }
}

impl SessionCommand {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resume => "enable",
            Self::Pause => "disable",
            Self::Snapshot => "snapshot",
            Self::Stop => "stop",
        }
    }
}

impl FromStr for SessionCommand {
    type Err = ParseSessionCommandError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let token = s.trim();
        if token.eq_ignore_ascii_case("enable") {
            Ok(Self::Resume)
        } else if token.eq_ignore_ascii_case("disable") {
            Ok(Self::Pause)
        } else if token.eq_ignore_ascii_case("snapshot") {
            Ok(Self::Snapshot)
        } else if token.eq_ignore_ascii_case("stop") {
            Ok(Self::Stop)
        } else {
            Err(ParseSessionCommandError)
        }
    }
}

#[derive(Debug, PartialEq, thiserror::Error)]
#[error("invalid control command")]
/// Input line that does not name a supported control command.
pub struct ParseSessionCommandError;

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
        assert_eq!(control.reserve_snapshot_checked(), Some(2));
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
