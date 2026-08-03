use std::io::Read;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Snapshot {
    Running,
    OutsideSyscall,
    Blocked {
        syscall_number: i64,
        argument_registers: [u64; 6],
    },
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("could not read the snapshot: {0}")]
    Read(#[source] std::io::Error),
    #[error("the snapshot ended before the {0}")]
    Incomplete(&'static str),
    #[error("invalid {field} value `{value}`: {source}")]
    Invalid {
        field: &'static str,
        value: String,
        #[source]
        source: std::num::ParseIntError,
    },
}

impl Snapshot {
    pub(super) fn from_read(mut reader: impl Read) -> Result<Self, SnapshotError> {
        let mut contents = String::new();
        reader
            .read_to_string(&mut contents)
            .map_err(SnapshotError::Read)?;
        Self::parse(&contents)
    }

    fn parse(contents: &str) -> Result<Self, SnapshotError> {
        let mut fields = contents.split_whitespace();
        let first = fields
            .next()
            .ok_or(SnapshotError::Incomplete("syscall number"))?;
        if first == "running" {
            return Ok(Self::Running);
        }

        let syscall_number = parse_decimal(first, "syscall number")?;
        if syscall_number == -1 {
            parse_hex(next(&mut fields, "stack pointer")?, "stack pointer")?;
            parse_hex(next(&mut fields, "program counter")?, "program counter")?;
            return Ok(Self::OutsideSyscall);
        }

        let mut argument_registers = [0; 6];
        for argument in &mut argument_registers {
            *argument = parse_hex(next(&mut fields, "argument register")?, "argument register")?;
        }
        parse_hex(next(&mut fields, "stack pointer")?, "stack pointer")?;
        parse_hex(next(&mut fields, "program counter")?, "program counter")?;

        Ok(Self::Blocked {
            syscall_number,
            argument_registers,
        })
    }
}

fn next<'a>(
    fields: &mut impl Iterator<Item = &'a str>,
    field: &'static str,
) -> Result<&'a str, SnapshotError> {
    fields.next().ok_or(SnapshotError::Incomplete(field))
}

fn parse_decimal(value: &str, field: &'static str) -> Result<i64, SnapshotError> {
    value.parse().map_err(|source| SnapshotError::Invalid {
        field,
        value: value.to_string(),
        source,
    })
}

fn parse_hex(value: &str, field: &'static str) -> Result<u64, SnapshotError> {
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    u64::from_str_radix(digits, 16).map_err(|source| SnapshotError::Invalid {
        field,
        value: value.to_string(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::{Snapshot, SnapshotError};
    use std::error::Error;

    #[test]
    fn parses_running_snapshot() {
        // GIVEN
        let contents = "running\n";

        // WHEN
        let snapshot = Snapshot::from_read(contents.as_bytes());

        // THEN
        assert_eq!(snapshot.unwrap(), Snapshot::Running);
    }

    #[test]
    fn parses_blocked_syscall_snapshot() {
        // GIVEN
        let contents = "0 0x3 0x7f00 0x20 0x0 0x10 0x1000 0x7fff 0x7f01\n";

        // WHEN
        let snapshot = Snapshot::from_read(contents.as_bytes());

        // THEN
        assert_eq!(
            snapshot.unwrap(),
            Snapshot::Blocked {
                syscall_number: 0,
                argument_registers: [3, 0x7f00, 0x20, 0, 0x10, 0x1000],
            }
        );
    }

    #[test]
    fn parses_kernel_outside_syscall_snapshot() {
        // GIVEN
        let contents = "-1 0x7fff 0x7f01\n";

        // WHEN
        let snapshot = Snapshot::from_read(contents.as_bytes());

        // THEN
        assert_eq!(snapshot.unwrap(), Snapshot::OutsideSyscall);
    }

    #[test]
    fn classifies_short_snapshot_as_incomplete() {
        // GIVEN
        let contents = "0 0x3 0x7f00\n";

        // WHEN
        let error = Snapshot::from_read(contents.as_bytes()).unwrap_err();

        // THEN
        assert!(matches!(
            error,
            SnapshotError::Incomplete("argument register")
        ));
    }

    #[test]
    fn invalid_snapshot_field_preserves_parse_source() {
        // GIVEN
        let contents = "invalid 0x7fff 0x7f01\n";

        // WHEN
        let error = Snapshot::from_read(contents.as_bytes()).unwrap_err();

        // THEN
        assert!(matches!(
            error,
            SnapshotError::Invalid {
                field: "syscall number",
                ..
            }
        ));
        assert!(error.source().is_some());
    }
}
