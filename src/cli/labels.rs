//! Typed profile-label command-line values.

use std::fmt;
use std::str::FromStr;

#[derive(Clone, Debug, PartialEq)]
/// Parsed `KEY=VALUE` profile label.
pub(crate) struct ProfileLabel {
    name: String,
    value: String,
}

impl ProfileLabel {
    pub(crate) fn into_parts(self) -> (String, String) {
        (self.name, self.value)
    }
}

impl FromStr for ProfileLabel {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (name, value) = input
            .split_once('=')
            .ok_or_else(|| "expected KEY=VALUE".to_string())?;
        if name.is_empty() {
            return Err("key must not be empty".to_string());
        }
        Ok(Self {
            name: name.to_string(),
            value: value.to_string(),
        })
    }
}

impl fmt::Display for ProfileLabel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}={}", self.name, self.value)
    }
}

#[derive(Clone, Debug, PartialEq)]
/// Profile label populated from a target environment variable.
pub(crate) struct LabelFromEnv {
    name: String,
    variable: String,
}

impl LabelFromEnv {
    pub(crate) fn variable(&self) -> &str {
        &self.variable
    }

    pub(crate) fn into_parts(self) -> (String, String) {
        (self.name, self.variable)
    }

    pub(crate) fn with_value(&self, value: String) -> ProfileLabel {
        ProfileLabel {
            name: self.name.clone(),
            value,
        }
    }
}

impl FromStr for LabelFromEnv {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (name, variable) = input.split_once('=').unwrap_or((input, input));
        if name.is_empty() {
            return Err("label name must not be empty".to_string());
        }
        if variable.is_empty() {
            return Err("environment variable name must not be empty".to_string());
        }
        if variable.contains('=') || variable.contains('\0') {
            return Err("environment variable name must not contain `=` or NUL".to_string());
        }
        Ok(Self {
            name: name.to_string(),
            variable: variable.to_string(),
        })
    }
}

impl fmt::Display for LabelFromEnv {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        LabelFromEnvArg {
            name: &self.name,
            variable: &self.variable,
        }
        .fmt(formatter)
    }
}

/// Renders a `(label, variable)` pair in the `[LABEL=]ENV_VAR` form that
/// [`LabelFromEnv`] parses.
pub(crate) struct LabelFromEnvArg<'a> {
    pub(crate) name: &'a str,
    pub(crate) variable: &'a str,
}

impl fmt::Display for LabelFromEnvArg<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.name == self.variable {
            formatter.write_str(self.variable)
        } else {
            write!(formatter, "{}={}", self.name, self.variable)
        }
    }
}
