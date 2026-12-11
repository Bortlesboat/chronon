//! Stack formatting and terminal rendering for dumps.

use std::io::{self, Write};

use chronon::{FrameList, FrameRef, HybridFrame, NativeThreadId, ThreadStatus};
use chronon_unwind::{ActivityRank, FrameLocals};
use colored::Colorize;

use crate::cli::formatter::{DisplayFilters, FrameFormatter};
use crate::cli::output::{print_no_frames, print_thread_header, symbols};
use crate::cli::source::SourceSnapshot;
use crate::cli::value_render::{FormatOptions, Formatter as ValueFormatter};
use crate::cli::PythonVersion;
use crate::profiler::unwinder::InitUnwinder;

use super::model::{
    print_dump_header, DumpHeader, NativeThreads, RenderedDump, RenderedInterpreter, RenderedThread,
};
use super::DumpOptions;

pub(super) fn display_filters(opts: &DumpOptions) -> DisplayFilters {
    DisplayFilters::new(
        opts.capture.filters_python_runtime(),
        opts.capture.hide_importlib(),
    )
}

fn build_frame_formatter<'a>(
    opts: &DumpOptions,
    source: &'a SourceSnapshot,
    python_version: Option<PythonVersion>,
    color: bool,
) -> FrameFormatter<'a> {
    let mut formatter = FrameFormatter::new(color)
        .with_opcodes(opts.capture.opcodes())
        .with_source_context(opts.display.source_context);
    if let Some(version) = python_version {
        formatter = formatter.with_python_version(version);
    }
    if opts.display.no_source {
        formatter
    } else {
        formatter.with_source(source)
    }
}

/// Copy visible native frames and synthetic markers before the sample borrow ends.
pub(super) struct CollectNativeDump<'a> {
    pub(super) opts: &'a DumpOptions,
}

impl crate::profiler::dump::NativeDumpCollector for CollectNativeDump<'_> {
    type Output = NativeThreads;

    fn collect<U: InitUnwinder>(&mut self, unwinder: &mut U) -> chronon::Result<Self::Output> {
        let filters = display_filters(self.opts).for_native_only();
        let mut threads = Vec::new();
        unwinder.for_each_thread_sample(|sample| {
            threads.push(chronon_unwind::DumpThreadResult {
                thread_info: chronon_unwind::ThreadInfo {
                    thread_id: sample.thread_id,
                    status: sample.status,
                    stack: native_dump_stack(sample.frames, filters),
                    incomplete_reason: sample.incomplete_reason.copied(),
                    python_frame_locals: None,
                    trace_context: sample.trace_context,
                    #[cfg(target_os = "linux")]
                    syscall: None,
                },
                stop_issue: None,
            });
            Ok(())
        })?;
        Ok(NativeThreads(threads))
    }
}

/// A Python-aware core unwinder can return real Python frames in native-only mode.
fn native_dump_stack(stack: &FrameList, filters: DisplayFilters) -> FrameList {
    // The Python iterator is empty for compact native stacks. Keep their representation.
    if !filters.runtime && stack.iter().all(|frame| frame.is_synthetic()) {
        return stack.clone();
    }
    let frames = stack
        .iter_all()
        .filter(|frame| !FrameFormatter::should_skip_frame_ref_with_filter(frame, filters))
        .filter_map(|frame| match frame {
            FrameRef::Native(frame) => Some(HybridFrame::Native(frame.clone())),
            FrameRef::Python(frame) if frame.is_synthetic() => {
                Some(HybridFrame::Python(frame.clone()))
            }
            FrameRef::Python(_) => None,
        })
        .collect();
    FrameList::from_hybrid(frames)
}

/// Format captured stacks. Show native stop issues only in hybrid mode.
pub(super) fn render_python_results(
    result: &[chronon_unwind::DumpInterpreterResult],
    opts: &DumpOptions,
    python_version: Option<PythonVersion>,
    source: &SourceSnapshot,
    format: FormatOptions,
    show_interpreter_ids: bool,
) -> RenderedDump {
    let filters = display_filters(opts);
    let mut formatter = build_frame_formatter(opts, source, python_version, format.color);
    let limits = if opts.capture.locals_mode() == Some(chronon::LocalRenderMode::Verbose) {
        chronon_python_engine::CaptureLimits::VERBOSE_DUMP
    } else {
        chronon_python_engine::CaptureLimits::NORMAL_DUMP
    };
    // Capture depth is at most three. Reserve escape, style, retry and copy costs
    // independently of terminal width and color before any value is formatted.
    let format_allowance = limits
        .storage
        .saturating_mul(128)
        .saturating_add(limits.occurrences.saturating_mul(2048));
    let mut locals = LocalOutput {
        values: ValueFormatter::new(format.color, format_allowance, format_allowance),
        width: format.width,
        notice: false,
    };
    let interpreters = result
        .iter()
        .map(|interpreter| RenderedInterpreter {
            interpreter_id: show_interpreter_ids.then_some(interpreter.interpreter_id),
            threads: interpreter
                .threads
                .iter()
                .map(|thread| {
                    let chronon_unwind::DumpThreadResult {
                        thread_info,
                        stop_issue,
                    } = thread;
                    let frames = render_python_stack(
                        &mut formatter,
                        &thread_info.stack,
                        thread_info.python_frame_locals.as_deref(),
                        filters,
                        opts.capture.locals_mode(),
                        &mut locals,
                    );
                    RenderedThread {
                        thread_id: thread_info.thread_id,
                        status: thread_info.status,
                        syscall: None,
                        frames,
                        incomplete_reason: thread_info.incomplete_reason,
                        native_stack_omission: if opts.capture.native() {
                            *stop_issue
                        } else {
                            None
                        },
                    }
                })
                .collect(),
        })
        .collect();

    RenderedDump { interpreters }
}

struct LocalOutput {
    values: ValueFormatter,
    width: usize,
    notice: bool,
}

/// Advance the locals iterator for every real Python frame, including hidden frames.
pub(super) fn visible_frames<'a>(
    stack: &'a FrameList,
    all_python_locals: Option<&'a [FrameLocals]>,
    filters: DisplayFilters,
) -> impl Iterator<Item = (FrameRef<'a>, Option<&'a FrameLocals>)> {
    static MISSING_LOCALS: FrameLocals =
        FrameLocals::unavailable(chronon_python_engine::preview::StopReason::StorageLimit);
    let mut locals = all_python_locals.map(|frames| frames.iter());
    stack.iter_all().filter_map(move |frame| {
        let frame_locals = match &frame {
            FrameRef::Python(python) if !python.is_synthetic() => locals
                .as_mut()
                .map(|locals| locals.next().unwrap_or(&MISSING_LOCALS)),
            _ => None,
        };
        (!FrameFormatter::should_skip_frame_ref_with_filter(&frame, filters))
            .then_some((frame, frame_locals))
    })
}

fn render_python_stack(
    formatter: &mut FrameFormatter<'_>,
    stack: &FrameList,
    all_python_locals: Option<&[chronon_unwind::FrameLocals]>,
    filters: DisplayFilters,
    locals_mode: Option<chronon::LocalRenderMode>,
    locals: &mut LocalOutput,
) -> Vec<String> {
    let mut rendered = Vec::with_capacity(stack.len());
    for (frame, locals_for_frame) in visible_frames(stack, all_python_locals, filters) {
        let rendered_frame = formatter.format_frame_ref_detailed(rendered.len(), &frame);
        let has_source = rendered_frame.has_source();
        let mut block = rendered_frame.into_text();
        if let (Some(mode), Some(frame_locals)) = (locals_mode, locals_for_frame) {
            let local_lines = crate::cli::commands::dump_locals::format_frame_locals(
                frame_locals,
                mode == chronon::LocalRenderMode::Verbose,
                locals.width,
                &mut locals.values,
            );
            if !local_lines.is_empty() {
                block.push('\n');
                if has_source {
                    block.push('\n');
                }
                for (index, line) in local_lines.iter().enumerate() {
                    if index > 0 {
                        block.push('\n');
                    }
                    block.push_str(line);
                }
            }
        }
        if locals.values.exhausted() && !locals.notice {
            // This fixed notice has reserved space outside the value allowance.
            block.push_str("\n               ... remaining locals omitted: format limit reached");
            locals.notice = true;
        }
        rendered.push(block);
    }

    rendered
}

pub(super) fn print_results(
    out: &mut impl Write,
    result: &RenderedDump,
    header: &DumpHeader<'_>,
    primary_thread_id: Option<NativeThreadId>,
) -> io::Result<()> {
    print_dump_header(out, header)?;

    for interpreter in &result.interpreters {
        if let Some(interpreter_id) = interpreter.interpreter_id {
            writeln!(
                out,
                "\n  {} {}",
                "Interpreter".bright_black(),
                format!("#{interpreter_id}").white().bold()
            )?;
        }

        let mut threads: Vec<_> = interpreter.threads.iter().collect();
        threads.sort_by_key(|t| dump_thread_sort_key(t.status, t.thread_id, primary_thread_id));

        for thread in threads {
            print_thread_header(out, thread.thread_id, thread.status)?;

            if let Some(syscall) = thread.syscall.as_deref() {
                writeln!(
                    out,
                    "      {} {}",
                    "Syscall:".bright_black(),
                    syscall.cyan()
                )?;
            }

            if thread.frames.is_empty() {
                print_no_frames(out)?;
            } else {
                for (index, frame) in thread.frames.iter().enumerate() {
                    if index > 0 {
                        writeln!(out)?;
                    }
                    writeln!(out, "{frame}")?;
                }
            }

            if let Some(ref reason) = thread.incomplete_reason {
                writeln!(
                    out,
                    "      {} {}",
                    symbols::WARNING.yellow(),
                    format!("Warning: incomplete stack trace - {reason}").yellow()
                )?;
            }

            if let Some(reason) = thread.native_stack_omission {
                let detail = match reason {
                    chronon_unwind::DumpThreadStopIssue::Pending => {
                        "the thread did not stop before the dump deadline"
                    }
                    chronon_unwind::DumpThreadStopIssue::UninterruptibleSleep => {
                        "the thread was in uninterruptible kernel sleep (D state)"
                    }
                };
                let suffix = if thread.frames.is_empty() {
                    ""
                } else {
                    "; showing Python frames only"
                };
                writeln!(
                    out,
                    "      {} Native frames unavailable: {detail}{suffix}.",
                    symbols::WARNING.yellow()
                )?;
            }
        }
    }

    writeln!(out)
}

pub(super) fn dump_thread_sort_key(
    status: ThreadStatus,
    thread_id: NativeThreadId,
    primary_thread_id: Option<NativeThreadId>,
) -> (std::cmp::Reverse<ActivityRank>, bool) {
    (
        std::cmp::Reverse(status.activity_rank()),
        primary_thread_id != Some(thread_id),
    )
}

#[cfg(target_os = "linux")]
pub(super) fn primary_thread_id_for_pid(target_pid: i32) -> Option<NativeThreadId> {
    u32::try_from(target_pid)
        .ok()
        .and_then(|pid| NativeThreadId::try_from(pid).ok())
}

#[cfg(target_os = "macos")]
pub(super) fn primary_thread_id_for_pid(_target_pid: i32) -> Option<NativeThreadId> {
    None
}

#[cfg(test)]
mod locals_tests {
    use super::*;
    use chronon_python_engine::{
        preview::{CapturedPart, CapturedValue, MissingData, SimpleValue},
        Variable,
    };

    fn stack() -> FrameList {
        FrameList::owned(vec![chronon::FrameInfo {
            file_name: "worker.py".into(),
            func_name: "worker".into(),
            location: Default::default(),
            opcode: None,
            entry_frame: Default::default(),
            basename_start: 0,
        }])
    }

    #[test]
    fn zero_value_allowance_still_reports_one_reserved_notice() {
        let locals = chronon_unwind::FrameLocals::new(
            false,
            MissingData::None,
            vec![Variable::new(
                CapturedPart::complete("answer".into()),
                CapturedValue::simple(SimpleValue::Int(42)),
                false,
            )],
        );
        let mut formatter = FrameFormatter::new(false);
        let mut locals_output = LocalOutput {
            values: ValueFormatter::new(false, 0, 0),
            width: 120,
            notice: false,
        };
        let first = render_python_stack(
            &mut formatter,
            &stack(),
            Some(&[locals]),
            DisplayFilters::default(),
            Some(chronon::LocalRenderMode::Normal),
            &mut locals_output,
        );
        assert!(first[0].contains("remaining locals omitted: format limit reached"));
        assert!(locals_output.values.exhausted());
        let second = render_python_stack(
            &mut formatter,
            &stack(),
            Some(&[chronon_unwind::FrameLocals::default()]),
            DisplayFilters::default(),
            Some(chronon::LocalRenderMode::Normal),
            &mut locals_output,
        );
        assert!(!second[0].contains("format limit reached"));
    }

    #[test]
    fn missing_aligned_results_are_visible() {
        let output = render_python_stack(
            &mut FrameFormatter::new(false),
            &stack(),
            Some(&[]),
            DisplayFilters::default(),
            Some(chronon::LocalRenderMode::Normal),
            &mut LocalOutput {
                values: ValueFormatter::new(false, 100_000, 100_000),
                width: 120,
                notice: false,
            },
        );
        assert!(output[0].contains("locals incomplete"));
    }
}
