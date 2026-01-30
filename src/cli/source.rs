//! Source file provider with caching.

use colored::Colorize;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};

pub struct SourceProvider {
    cache: HashMap<String, Vec<String>>,
}

impl SourceProvider {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    pub fn get_lines(&mut self, file_path: &str) -> Option<&[String]> {
        if !self.cache.contains_key(file_path) {
            if let Some(lines) = Self::read_file(file_path) {
                self.cache.insert(file_path.to_string(), lines);
            } else {
                return None;
            }
        }

        self.cache.get(file_path).map(std::vec::Vec::as_slice)
    }

    pub fn get_line(&mut self, file_path: &str, lineno: i32) -> Option<&str> {
        if lineno <= 0 {
            return None;
        }
        // Safety: lineno > 0 after the check above, so the cast is lossless.
        let index = (lineno - 1) as usize;
        self.get_lines(file_path)
            .and_then(|lines| lines.get(index))
            .map(std::string::String::as_str)
    }

    pub fn get_highlighted_line(
        &mut self,
        file_path: &str,
        lineno: i32,
        column: i32,
        end_column: i32,
    ) -> Option<String> {
        if lineno <= 0 || file_path == "~" || file_path.starts_with('<') {
            return None;
        }

        let line = self.get_line(file_path, lineno)?;
        let leading_ws = line.len() - line.trim_start().len();

        if column < 0 || end_column < 0 {
            return Some(format!(
                "                {}",
                line.trim_start().bright_black()
            ));
        }

        // Safety: column >= 0 and end_column >= 0 after the check above.
        let col_start = (column as usize).saturating_sub(leading_ws);
        let col_end = (end_column as usize).saturating_sub(leading_ws);
        let trimmed = line.trim_start();

        if col_start >= trimmed.len() || col_end <= col_start {
            return Some(format!("                {}", trimmed.bright_black()));
        }

        let actual_end = col_end.min(trimmed.len());

        if col_start > actual_end {
            return Some(format!("                {}", trimmed.bright_black()));
        }

        let before = &trimmed[..col_start];
        let highlight = &trimmed[col_start..actual_end];
        let after = &trimmed[actual_end..];

        Some(format!(
            "                {}{}{}",
            before.bright_black(),
            highlight.white().bold().underline(),
            after.bright_black()
        ))
    }

    fn read_file(path: &str) -> Option<Vec<String>> {
        let file = File::open(path).ok()?;
        let reader = BufReader::new(file);
        Some(reader.lines().map_while(Result::ok).collect())
    }
}

impl Default for SourceProvider {
    fn default() -> Self {
        Self::new()
    }
}
