use std::num::NonZeroU64;
use std::str::FromStr;

use anyhow::{Context, Result};
use chronon_formats::collectors::binary_format::ProfileProcessId;
use chronon_unwind::NativeThreadId;

#[derive(Debug, thiserror::Error)]
pub enum QueryInputError {
    #[error("invalid frame handle {input:?}: {source}")]
    InvalidFrameHandle {
        input: String,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("invalid stack handle {input:?}: {source}")]
    InvalidStackHandle {
        input: String,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("frame ID must be non-negative, got {value}")]
    NegativeFrameId { value: i64 },
    #[error("stack ID must be non-negative, got {value}")]
    NegativeStackId { value: i64 },
    #[error("invalid time value {input:?}")]
    InvalidTime { input: String },
    #[error("time value is too large: {input:?}")]
    TimeTooLarge { input: String },
    #[error("{field} does not fit in SQLite INTEGER: {value}")]
    IntegerOutOfRange { field: &'static str, value: u64 },
    #[error("range end {to_us}us must be greater than start {from_us}us")]
    InvalidRange { from_us: u64, to_us: u64 },
    #[error("invalid range {input:?}; expected <start>..<end>")]
    InvalidRangeSyntax { input: String },
    #[error("bucket width must be greater than zero")]
    ZeroBucketWidth,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct QueryBounds {
    pub(crate) from_us: i64,
    pub(crate) to_us: i64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SqlScope {
    pub(crate) from_us: Option<i64>,
    pub(crate) to_us: Option<i64>,
    pub(crate) thread_id: Option<i64>,
    pub(crate) process_id: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct FrameId(i64);

impl FrameId {
    pub fn new(value: i64) -> std::result::Result<Self, QueryInputError> {
        if value < 0 {
            return Err(QueryInputError::NegativeFrameId { value });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl TryFrom<i64> for FrameId {
    type Error = QueryInputError;

    fn try_from(value: i64) -> std::result::Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl FromStr for FrameId {
    type Err = QueryInputError;

    fn from_str(input: &str) -> std::result::Result<Self, Self::Err> {
        let value = input
            .strip_prefix('f')
            .unwrap_or(input)
            .parse::<i64>()
            .map_err(|source| QueryInputError::InvalidFrameHandle {
                input: input.to_string(),
                source,
            })?;
        Self::new(value)
    }
}

impl std::fmt::Display for FrameId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "f{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct StackId(i64);

impl StackId {
    pub fn new(value: i64) -> std::result::Result<Self, QueryInputError> {
        if value < 0 {
            return Err(QueryInputError::NegativeStackId { value });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }

    pub(crate) fn from_index(index: usize) -> Result<Self> {
        Ok(Self(usize_to_i64(index, "stack ID")?))
    }

    pub(crate) fn index(self) -> Result<usize> {
        usize::try_from(self.0).context("stack ID does not fit usize")
    }
}

impl TryFrom<i64> for StackId {
    type Error = QueryInputError;

    fn try_from(value: i64) -> std::result::Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl FromStr for StackId {
    type Err = QueryInputError;

    fn from_str(input: &str) -> std::result::Result<Self, Self::Err> {
        let value = input
            .strip_prefix('s')
            .unwrap_or(input)
            .parse::<i64>()
            .map_err(|source| QueryInputError::InvalidStackHandle {
                input: input.to_string(),
                source,
            })?;
        Self::new(value)
    }
}

impl std::fmt::Display for StackId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "s{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackFilter {
    Contains(FrameId),
    Stack(StackId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BucketWidth(NonZeroU64);

impl BucketWidth {
    pub(crate) fn new(value: u64) -> std::result::Result<Self, QueryInputError> {
        let value = NonZeroU64::new(value).ok_or(QueryInputError::ZeroBucketWidth)?;
        checked_sql_u64(value.get(), "bucket width")?;
        Ok(Self(value))
    }

    pub(crate) fn get(self) -> u64 {
        self.0.get()
    }

    pub(crate) fn sql(self) -> i64 {
        i64::try_from(self.get()).expect("BucketWidth validates SQLite range")
    }

    pub(crate) fn checked_end(self, start: i64) -> Result<i64> {
        start
            .checked_add(self.sql())
            .with_context(|| "bucket end does not fit in SQLite INTEGER")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopSort {
    SelfTime,
    Cumulative,
}

impl TopSort {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SelfTime => "self",
            Self::Cumulative => "cumulative",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadScope {
    Thread(NativeThreadId),
    Stream {
        process_id: ProfileProcessId,
        thread_id: NativeThreadId,
    },
}

impl ThreadScope {
    #[must_use]
    pub const fn thread_id(self) -> NativeThreadId {
        match self {
            Self::Thread(thread_id) | Self::Stream { thread_id, .. } => thread_id,
        }
    }

    #[must_use]
    pub const fn process_id(self) -> Option<ProfileProcessId> {
        match self {
            Self::Thread(_) => None,
            Self::Stream { process_id, .. } => Some(process_id),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryScope {
    from_us: Option<u64>,
    to_us: Option<u64>,
    thread: Option<ThreadScope>,
}

impl QueryScope {
    pub fn new(
        from_us: Option<u64>,
        to_us: Option<u64>,
        thread: Option<ThreadScope>,
    ) -> std::result::Result<Self, QueryInputError> {
        if let (Some(from_us), Some(to_us)) = (from_us, to_us) {
            if to_us <= from_us {
                return Err(QueryInputError::InvalidRange { from_us, to_us });
            }
        }
        if let Some(value) = from_us {
            checked_sql_u64(value, "scope start")?;
        }
        if let Some(value) = to_us {
            checked_sql_u64(value, "scope end")?;
        }
        Ok(Self {
            from_us,
            to_us,
            thread,
        })
    }

    #[must_use]
    pub const fn from_us(&self) -> Option<u64> {
        self.from_us
    }

    #[must_use]
    pub const fn to_us(&self) -> Option<u64> {
        self.to_us
    }

    #[must_use]
    pub const fn thread(&self) -> Option<ThreadScope> {
        self.thread
    }

    #[must_use]
    pub const fn thread_id(&self) -> Option<NativeThreadId> {
        match self.thread {
            Some(thread) => Some(thread.thread_id()),
            None => None,
        }
    }

    #[must_use]
    pub const fn process_id(&self) -> Option<ProfileProcessId> {
        match self.thread {
            Some(thread) => thread.process_id(),
            None => None,
        }
    }

    pub(crate) fn sql_bounds(&self) -> Result<SqlScope> {
        Ok(SqlScope {
            from_us: opt_i64(self.from_us)?,
            to_us: opt_i64(self.to_us)?,
            thread_id: self
                .thread_id()
                .map(|id| u64_to_i64(id.as_u64(), "thread ID"))
                .transpose()?,
            process_id: self.process_id().map(|id| i64::from(id.as_u32())),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimeRange {
    from_us: u64,
    to_us: u64,
}

impl TimeRange {
    pub fn new(from_us: u64, to_us: u64) -> std::result::Result<Self, QueryInputError> {
        if to_us <= from_us {
            return Err(QueryInputError::InvalidRange { from_us, to_us });
        }
        checked_sql_u64(from_us, "range start")?;
        checked_sql_u64(to_us, "range end")?;
        Ok(Self { from_us, to_us })
    }

    #[must_use]
    pub const fn from_us(&self) -> u64 {
        self.from_us
    }

    #[must_use]
    pub const fn to_us(&self) -> u64 {
        self.to_us
    }
}

pub fn parse_frame_handle(value: &str) -> std::result::Result<FrameId, QueryInputError> {
    value.parse()
}

pub fn parse_time_spec(value: &str) -> std::result::Result<u64, QueryInputError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(QueryInputError::InvalidTime {
            input: value.to_string(),
        });
    }
    let (number, scale) = if let Some(number) = value.strip_suffix("us") {
        (number, 1)
    } else if let Some(number) = value.strip_suffix("ms") {
        (number, 1_000)
    } else if let Some(number) = value.strip_suffix('s') {
        (number, 1_000_000)
    } else {
        (value, 1)
    };
    parse_scaled_decimal(number, scale).map_err(|error| match error {
        ScaledDecimalError::Invalid => QueryInputError::InvalidTime {
            input: value.to_string(),
        },
        ScaledDecimalError::Overflow => QueryInputError::TimeTooLarge {
            input: value.to_string(),
        },
    })
}

pub fn parse_range(value: &str) -> std::result::Result<TimeRange, QueryInputError> {
    value.parse()
}

impl FromStr for TimeRange {
    type Err = QueryInputError;

    fn from_str(input: &str) -> std::result::Result<Self, Self::Err> {
        let (from, to) =
            input
                .split_once("..")
                .ok_or_else(|| QueryInputError::InvalidRangeSyntax {
                    input: input.to_string(),
                })?;
        Self::new(parse_time_spec(from)?, parse_time_spec(to)?)
    }
}

pub(crate) fn opt_i64(value: Option<u64>) -> Result<Option<i64>> {
    value
        .map(|value| u64_to_i64(value, "query bound"))
        .transpose()
}

pub(crate) fn u64_to_i64(value: u64, name: &str) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("{name} does not fit in SQLite INTEGER"))
}

fn checked_sql_u64(value: u64, field: &'static str) -> std::result::Result<i64, QueryInputError> {
    i64::try_from(value).map_err(|_| QueryInputError::IntegerOutOfRange { field, value })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScaledDecimalError {
    Invalid,
    Overflow,
}

fn parse_scaled_decimal(number: &str, scale: u64) -> std::result::Result<u64, ScaledDecimalError> {
    let mut parts = number.split('.');
    let whole = parts.next().ok_or(ScaledDecimalError::Invalid)?;
    let fraction = parts.next();
    if parts.next().is_some()
        || (whole.is_empty() && fraction.is_none_or(str::is_empty))
        || !whole.bytes().all(|digit| digit.is_ascii_digit())
        || fraction.is_some_and(|digits| !digits.bytes().all(|digit| digit.is_ascii_digit()))
    {
        return Err(ScaledDecimalError::Invalid);
    }
    let whole = whole.bytes().try_fold(0_u64, |value, digit| {
        value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(digit - b'0')))
            .ok_or(ScaledDecimalError::Overflow)
    })?;
    let whole = whole
        .checked_mul(scale)
        .ok_or(ScaledDecimalError::Overflow)?;
    let fraction_tenths = fraction
        .unwrap_or_default()
        .bytes()
        .rev()
        .fold(0_u128, |carry, digit| {
            (u128::from(digit - b'0') * (u128::from(scale) * 10) + carry) / 10
        });
    let fraction =
        u64::try_from((fraction_tenths + 5) / 10).map_err(|_| ScaledDecimalError::Overflow)?;
    whole
        .checked_add(fraction)
        .ok_or(ScaledDecimalError::Overflow)
}

pub(crate) fn usize_to_i64(value: usize, name: &str) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("{name} does not fit in SQLite INTEGER"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ranges_and_handles() -> Result<()> {
        assert_eq!(parse_time_spec("1.5s")?, 1_500_000);
        assert_eq!(parse_time_spec("25ms")?, 25_000);
        assert_eq!(parse_time_spec("1.9us")?, 2);
        assert_eq!(parse_time_spec("0.0000009s")?, 1);
        assert_eq!(parse_time_spec("0.4us")?, 0);
        assert_eq!(parse_frame_handle("f123")?, FrameId::new(123)?);
        assert_eq!("s456".parse::<StackId>()?, StackId::new(456)?);
        assert!(matches!(
            parse_frame_handle("f-1"),
            Err(QueryInputError::NegativeFrameId { value: -1 })
        ));
        assert_eq!(parse_range("1ms..2ms")?, TimeRange::new(1_000, 2_000)?);
        assert!(matches!(
            parse_time_spec("1e30s"),
            Err(QueryInputError::InvalidTime { .. })
        ));
        assert!(matches!(
            QueryScope::new(Some(2), Some(1), None),
            Err(QueryInputError::InvalidRange {
                from_us: 2,
                to_us: 1
            })
        ));
        assert!(matches!(
            QueryScope::new(Some(u64::MAX), None, None),
            Err(QueryInputError::IntegerOutOfRange {
                field: "scope start",
                value: u64::MAX
            })
        ));
        Ok(())
    }
}
