//! Test fixture loading utilities for real data tests.
//!
//! This module provides utilities for loading test data captured from real
//! Python processes.

use serde::Deserialize;
use std::path::PathBuf;

/// Get the path to the fixtures directory.
fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

/// A captured linetable from a real Python function.
#[derive(Debug, Clone)]
pub(crate) struct LinetableFixture {
    pub(crate) function_name: String,
    pub(crate) firstlineno: i32,
    pub(crate) linetable: Vec<u8>,
    pub(crate) positions: Vec<Position>,
}

/// Full position info from `code.co_positions()`
#[derive(Debug, Clone)]
pub(crate) struct Position {
    pub(crate) offset: usize,
    pub(crate) lineno: i32,
    pub(crate) end_lineno: i32,
    pub(crate) column: i32,
    pub(crate) end_column: i32,
}

#[derive(Deserialize)]
struct JsonLinetableFixture {
    function_name: String,
    firstlineno: i32,
    linetable: Vec<u8>,
    positions: Vec<JsonPosition>,
}

#[derive(Deserialize)]
struct JsonPosition {
    offset: usize,
    lineno: Option<i32>,
    end_lineno: Option<i32>,
    column: Option<i32>,
    end_column: Option<i32>,
}

/// Load all linetable fixtures from the fixtures directory.
pub(crate) fn load_linetable_fixtures() -> Vec<LinetableFixture> {
    let dir = fixtures_dir().join("linetables");
    let mut fixtures = Vec::new();

    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("Failed to read fixtures dir {}: {e}", dir.display());
            return fixtures;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") {
            match std::fs::read_to_string(&path) {
                Ok(content) => match serde_json::from_str::<Vec<JsonLinetableFixture>>(&content) {
                    Ok(json_fixtures) => {
                        for jf in json_fixtures {
                            fixtures.push(LinetableFixture {
                                function_name: jf.function_name,
                                firstlineno: jf.firstlineno,
                                linetable: jf.linetable,
                                positions: jf
                                    .positions
                                    .into_iter()
                                    .filter_map(|p| {
                                        Some(Position {
                                            offset: p.offset,
                                            lineno: p.lineno?,
                                            end_lineno: p.end_lineno?,
                                            column: p.column?,
                                            end_column: p.end_column?,
                                        })
                                    })
                                    .collect(),
                            });
                        }
                    }
                    Err(e) => eprintln!("Failed to parse {}: {e}", path.display()),
                },
                Err(e) => eprintln!("Failed to read {}: {e}", path.display()),
            }
        }
    }

    fixtures
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_linetable_fixtures() {
        // GIVEN
        // (no setup needed - relies on fixture files existing on disk)

        // WHEN
        let fixtures = load_linetable_fixtures();

        // THEN
        assert!(
            fixtures.len() >= 25,
            "Expected at least 25 fixtures, got {}",
            fixtures.len()
        );
    }
}
