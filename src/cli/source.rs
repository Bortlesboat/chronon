//! Source file provider with caching.

use chronon::LocationInfo;
use colored::Colorize;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};

/// Caches successful source-file reads for one dump.
///
/// Missing files are not cached, so a later frame can retry the read.
pub(super) struct SourceProvider {
    cache: HashMap<String, Vec<String>>,
    #[cfg(target_os = "linux")]
    pid: Option<i32>,
}

impl SourceProvider {
    pub(super) fn new() -> Self {
        Self {
            cache: HashMap::new(),
            #[cfg(target_os = "linux")]
            pid: None,
        }
    }

    pub(super) fn for_process(_pid: i32) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            pid: (_pid > 0).then_some(_pid),
            ..Self::new()
        }
    }

    fn get_lines(&mut self, file_path: &str) -> Option<&[String]> {
        if !self.cache.contains_key(file_path) {
            let lines = self.read_file(file_path)?;
            self.cache.insert(file_path.to_string(), lines);
        }

        self.cache.get(file_path).map(Vec::as_slice)
    }

    pub(super) fn get_highlighted_context(
        &mut self,
        file_path: &str,
        location: &LocationInfo,
        context_lines: usize,
    ) -> Option<String> {
        let lineno = location.lineno;
        if lineno <= 0 || file_path == "~" || file_path.starts_with('<') {
            return None;
        }

        let target_idx = (lineno - 1) as usize;
        let lines = self.get_lines(file_path)?;
        if target_idx >= lines.len() {
            return None;
        }

        let start = target_idx.saturating_sub(context_lines);
        let end = target_idx
            .saturating_add(context_lines)
            .min(lines.len().saturating_sub(1));
        let number_width = (end + 1).to_string().len().max(2);

        let rendered = (start..=end)
            .zip(&lines[start..=end])
            .map(|(idx, line)| {
                format_source_context_line(
                    idx + 1,
                    number_width,
                    line,
                    idx == target_idx,
                    location.column,
                    location.end_column,
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        Some(rendered)
    }

    fn read_file(&self, path: &str) -> Option<Vec<String>> {
        #[cfg(target_os = "linux")]
        let file = if let Some(pid) = self.pid {
            let root = std::path::PathBuf::from(format!("/proc/{pid}/root"));
            let mut path = std::path::PathBuf::from(path);
            if path.is_relative() {
                let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
                let prefix = std::fs::read_link(&root).ok()?;
                path = std::path::Path::new("/")
                    .join(cwd.strip_prefix(prefix).ok()?)
                    .join(path);
            }
            chronon_process::proc_maps::open_in_root(&root, &path)
                .or_else(|error| {
                    if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EPERM))
                        && chronon_process::proc_maps::shares_filesystem(pid)
                    {
                        return chronon_process::proc_maps::open_regular(&path);
                    }
                    Err(error)
                })
                .ok()?
        } else {
            File::open(path).ok()?
        };
        #[cfg(not(target_os = "linux"))]
        let file = File::open(path).ok()?;
        let reader = BufReader::new(file);
        Some(reader.lines().map_while(Result::ok).collect())
    }
}

fn format_source_context_line(
    line_number: usize,
    number_width: usize,
    line: &str,
    is_target: bool,
    column: i32,
    end_column: i32,
) -> String {
    let marker = if is_target {
        ">".green().bold().to_string()
    } else {
        " ".to_string()
    };
    let line_number = if is_target {
        format!("{line_number:>number_width$}")
            .green()
            .bold()
            .to_string()
    } else {
        format!("{line_number:>number_width$}")
            .bright_black()
            .to_string()
    };

    let code = if is_target {
        highlight_source_line(line, column, end_column)
    } else {
        line.bright_black().to_string()
    };

    format!(
        "          {} {} {} {}",
        marker,
        line_number,
        "|".bright_black(),
        code
    )
}

fn highlight_source_line(line: &str, column: i32, end_column: i32) -> String {
    if column < 0 || end_column < 0 {
        return line.white().to_string();
    }

    let col_start = column as usize;
    let col_end = end_column as usize;
    if col_start >= line.len() || col_end <= col_start {
        return line.white().to_string();
    }

    let actual_end = col_end.min(line.len());
    if !line.is_char_boundary(col_start) || !line.is_char_boundary(actual_end) {
        return line.white().to_string();
    }

    let before = &line[..col_start];
    let highlight = &line[col_start..actual_end];
    let after = &line[actual_end..];

    format!(
        "{}{}{}",
        before.white(),
        highlight.white().bold().underline(),
        after.white()
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::SourceProvider;

    #[test]
    fn missing_source_files_are_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.py");
        let path = path.to_str().unwrap();
        let mut provider = SourceProvider::new();

        assert!(provider.get_lines(path).is_none());
        fs::write(path, "print('created later')\n").unwrap();
        assert_eq!(
            provider.get_lines(path).unwrap(),
            ["print('created later')"]
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn inaccessible_target_does_not_use_host_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.py");
        fs::write(&path, "host source").unwrap();
        assert!(SourceProvider::for_process(i32::MAX)
            .get_lines(path.to_str().unwrap())
            .is_none());
    }
}
