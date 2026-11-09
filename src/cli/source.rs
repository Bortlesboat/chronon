//! Bounded source acquisition and rendering from owned source text.

use chronon::LocationInfo;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;

use super::formatter::style_text;

/// Source acquisition for one dump. Each requested path is read at most once.
pub(super) struct SourceProvider {
    cache: HashMap<String, Option<SourceFile>>,
    remaining_bytes: usize,
    #[cfg(target_os = "linux")]
    pid: Option<i32>,
}

impl SourceProvider {
    pub(super) fn new() -> Self {
        Self {
            cache: HashMap::new(),
            remaining_bytes: 8 << 20,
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

    /// Finish source acquisition before the dump formatter receives the snapshot.
    pub(super) fn capture<'a>(
        mut self,
        frames: impl IntoIterator<Item = &'a chronon::FrameInfo>,
    ) -> SourceSnapshot {
        for frame in frames {
            let path = frame.file_name.as_ref();
            if frame.is_synthetic() || path.starts_with('<') || self.cache.contains_key(path) {
                continue;
            }
            if self.cache.len() >= 1024 || self.remaining_bytes == 0 {
                break;
            }
            let metadata_cost = path.len().saturating_mul(2).saturating_add(128);
            let Some(remaining) = self.remaining_bytes.checked_sub(metadata_cost) else {
                break;
            };
            self.remaining_bytes = remaining;
            let source = self.read_file(path, remaining.saturating_sub(1).min(1 << 20));
            self.cache.insert(path.to_owned(), source);
        }
        SourceSnapshot { files: self.cache }
    }

    fn read_file(&mut self, path: &str, limit: usize) -> Option<SourceFile> {
        #[cfg(target_os = "linux")]
        let mut file = if let Some(pid) = self.pid {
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
        let mut file = File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        let cap = usize::try_from(metadata.len())
            .unwrap_or(limit)
            .min(limit)
            .saturating_add(1);
        self.remaining_bytes = self.remaining_bytes.checked_sub(cap)?;
        let mut bytes = vec![0; cap];
        let mut filled = 0;
        while filled < cap {
            let read = file.read(&mut bytes[filled..]).ok()?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        let mut complete = filled < cap;
        bytes.truncate(filled);
        if !complete {
            // A byte cap must not turn a partial line into apparently complete source.
            bytes.truncate(limit);
            let end = bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |index| index + 1);
            bytes.truncate(end);
        }
        let mut text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => {
                let valid_end = error.utf8_error().valid_up_to();
                let mut bytes = error.into_bytes();
                let end = bytes[..valid_end].iter().rposition(|byte| *byte == b'\n')? + 1;
                bytes.truncate(end);
                complete = false;
                String::from_utf8(bytes).ok()?
            }
        };
        // Charge the index to the acquisition budget. Rendering then visits
        // only the requested lines, rather than rescanning the entire file.
        let line_count = text.lines().count();
        let indexed_count = line_count.min(self.remaining_bytes / size_of::<u32>());
        self.remaining_bytes -= indexed_count * size_of::<u32>();
        let mut line_starts = Vec::with_capacity(indexed_count);
        let mut end = 0;
        for line in text.split_inclusive('\n').take(indexed_count) {
            line_starts.push(u32::try_from(end).ok()?);
            end += line.len();
        }
        if indexed_count < line_count {
            text.truncate(end);
            complete = false;
        }
        Some(SourceFile {
            text,
            line_starts,
            complete,
        })
    }
}

struct SourceFile {
    text: String,
    line_starts: Vec<u32>,
    complete: bool,
}

/// Owned source text with no process or filesystem capability.
#[derive(Default)]
pub(super) struct SourceSnapshot {
    files: HashMap<String, Option<SourceFile>>,
}

impl SourceSnapshot {
    pub(super) fn get_highlighted_context(
        &self,
        file_path: &str,
        location: &LocationInfo,
        context_lines: usize,
        remaining_bytes: &mut usize,
        color: bool,
    ) -> Option<String> {
        if *remaining_bytes == 0 {
            return None;
        }
        let lineno = location.lineno;
        if lineno <= 0 || file_path == "~" || file_path.starts_with('<') {
            return None;
        }

        let target_idx = (lineno - 1) as usize;
        let source = self.files.get(file_path)?.as_ref()?;
        if target_idx >= source.line_starts.len() {
            return None;
        }
        let start = target_idx.saturating_sub(context_lines);
        let count = target_idx
            .saturating_add(context_lines)
            .saturating_add(1)
            .saturating_sub(start);
        // A source line can contain a whole file. Bound both copies and line metadata.
        let mut lines = Vec::new();
        let mut cut = false;
        for line in source.text[source.line_starts[start] as usize..]
            .lines()
            .take(count)
        {
            let cost = line.len().saturating_mul(8).saturating_add(256);
            let Some(left) = remaining_bytes.checked_sub(cost) else {
                *remaining_bytes = 0;
                cut = true;
                break;
            };
            *remaining_bytes = left;
            lines.push(line);
        }
        if target_idx - start >= lines.len() {
            return None;
        }
        let end = start + lines.len() - 1;
        let number_width = (end + 1).to_string().len().max(2);
        let mut rendered = lines
            .iter()
            .enumerate()
            .map(|(offset, line)| {
                let index = start + offset;
                format_source_context_line(
                    index + 1,
                    number_width,
                    line,
                    index == target_idx,
                    location.column,
                    location.end_column,
                    color,
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        if cut || (!source.complete && lines.len() < count) {
            rendered.push_str("\n          ... source context incomplete");
        }

        Some(rendered)
    }
}

fn format_source_context_line(
    line_number: usize,
    number_width: usize,
    line: &str,
    is_target: bool,
    column: i32,
    end_column: i32,
    color: bool,
) -> String {
    let marker = if is_target {
        style_text(">", "1;32", color)
    } else {
        " ".to_string()
    };
    let line_number = if is_target {
        style_text(&format!("{line_number:>number_width$}"), "1;32", color)
    } else {
        style_text(&format!("{line_number:>number_width$}"), "90", color)
    };

    let code = if is_target {
        highlight_source_line(line, column, end_column, color)
    } else {
        style_text(line, "90", color)
    };

    format!(
        "          {} {} {} {}",
        marker,
        line_number,
        style_text("|", "90", color),
        code
    )
}

fn highlight_source_line(line: &str, column: i32, end_column: i32, color: bool) -> String {
    if column < 0 || end_column < 0 {
        return style_text(line, "37", color);
    }

    let col_start = column as usize;
    let col_end = end_column as usize;
    if col_start >= line.len() || col_end <= col_start {
        return style_text(line, "37", color);
    }

    let actual_end = col_end.min(line.len());
    if !line.is_char_boundary(col_start) || !line.is_char_boundary(actual_end) {
        return style_text(line, "37", color);
    }

    let before = &line[..col_start];
    let highlight = &line[col_start..actual_end];
    let after = &line[actual_end..];

    format!(
        "{}{}{}",
        style_text(before, "37", color),
        style_text(highlight, "1;4;37", color),
        style_text(after, "37", color)
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{SourceProvider, SourceSnapshot};

    #[test]
    fn captured_source_is_owned_after_the_file_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.py");
        let text = format!("{}first\nsecond\r\n", "# padding\n".repeat(20_000));
        fs::write(&path, &text).unwrap();
        let mut provider = SourceProvider::new();
        let source = provider.read_file(path.to_str().unwrap(), 1 << 20).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(source.text, text);
        assert!(source.complete);
        let snapshot = SourceSnapshot {
            files: [(path.to_string_lossy().into_owned(), Some(source))].into(),
        };
        let location = chronon::LocationInfo {
            lineno: 20_002,
            ..Default::default()
        };
        let first = snapshot
            .get_highlighted_context(path.to_str().unwrap(), &location, 0, &mut 10_000, false)
            .unwrap();
        let mut remaining = 8 << 20;
        for _ in 0..100 {
            assert_eq!(
                snapshot
                    .get_highlighted_context(
                        path.to_str().unwrap(),
                        &location,
                        0,
                        &mut remaining,
                        false
                    )
                    .unwrap(),
                first
            );
        }
        assert!(snapshot
            .get_highlighted_context(path.to_str().unwrap(), &location, 0, &mut 1, false)
            .is_none());
        assert!(!first.contains('\r'));
        assert!(!first.contains('\x1b'));
        assert!(first.contains("second"));
        let colored = snapshot
            .get_highlighted_context(path.to_str().unwrap(), &location, 0, &mut 10_000, true)
            .unwrap();
        assert!(colored.contains('\x1b'));
        assert_eq!(chronon_test_support::strip_ansi(&colored), first);
    }

    #[test]
    fn source_decoding_keeps_valid_lines_within_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid.py");
        fs::write(&path, [0xff; 100]).unwrap();
        let mut provider = SourceProvider::new();
        provider.remaining_bytes = 200;
        assert!(provider.read_file(path.to_str().unwrap(), 150).is_none());
        assert_eq!(provider.remaining_bytes, 99);
        assert!(provider.read_file(path.to_str().unwrap(), 150).is_none());
        assert_eq!(provider.remaining_bytes, 99);

        fs::write(&path, b"work()\n# caf\xe9\n").unwrap();
        let source = provider.read_file(path.to_str().unwrap(), 150).unwrap();
        assert_eq!(source.text, "work()\n");
        assert!(!source.complete);
    }

    #[test]
    fn source_limit_keeps_only_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.py");
        fs::write(&path, "first\nsecond\n").unwrap();
        for (limit, budget) in [(9, 8 << 20), (1024, 18)] {
            let mut provider = SourceProvider::new();
            provider.remaining_bytes = budget;
            let source = provider.read_file(path.to_str().unwrap(), limit).unwrap();
            assert_eq!(source.text, "first\n");
            assert!(!source.complete);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn inaccessible_target_does_not_use_host_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.py");
        fs::write(&path, "host source").unwrap();
        assert!(SourceProvider::for_process(i32::MAX)
            .read_file(path.to_str().unwrap(), 1024)
            .is_none());
    }
}
