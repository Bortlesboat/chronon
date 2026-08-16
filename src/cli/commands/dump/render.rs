//! Stack formatting and terminal rendering for dumps.

use std::io::{self, Write};

use chronon::FrameList;
use chronon::{NativeThreadId, ThreadStatus};
use chronon_unwind::ActivityRank;
use colored::Colorize;

use crate::cli::formatter::{DisplayFilters, FrameFormatter};
use crate::cli::output::{print_no_frames, print_thread_header, symbols};
use crate::cli::source::SourceProvider;
use crate::cli::PythonVersion;
use crate::profiler::unwinder::InitUnwinder;

use super::model::{
    print_dump_header, DumpHeader, RenderedDump, RenderedInterpreter, RenderedThread,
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
    source_provider: &'a mut SourceProvider,
    python_version: Option<PythonVersion>,
) -> FrameFormatter<'a> {
    let mut formatter = FrameFormatter::new()
        .with_opcodes(opts.capture.opcodes())
        .with_source_context(opts.display.source_context);
    if let Some(version) = python_version {
        formatter = formatter.with_python_version(version);
    }
    if opts.display.no_source {
        formatter
    } else {
        formatter.with_source(source_provider)
    }
}

pub(super) struct RenderNativeDump<'a> {
    pub(super) opts: &'a DumpOptions,
}

impl crate::profiler::dump::NativeDumpCollector for RenderNativeDump<'_> {
    type Output = RenderedDump;

    fn collect<U: InitUnwinder>(&mut self, unwinder: &mut U) -> chronon::Result<Self::Output> {
        collect_native_only_threads(unwinder, self.opts)
    }
}

fn collect_native_only_threads<U: InitUnwinder>(
    unwinder: &mut U,
    opts: &DumpOptions,
) -> chronon::Result<RenderedDump> {
    let mut source_provider = SourceProvider::new();
    let filters = display_filters(opts).for_native_only();
    let mut formatter = build_frame_formatter(opts, &mut source_provider, None);
    let mut threads = Vec::new();
    unwinder.for_each_thread_sample(|sample| {
        threads.push(RenderedThread {
            thread_id: sample.thread_id,
            status: sample.status,
            syscall: None,
            frames: render_native_only_stack(&mut formatter, sample.frames, filters),
            incomplete_reason: sample.incomplete_reason.copied(),
        });
        Ok(())
    })?;

    Ok(RenderedDump {
        interpreters: vec![RenderedInterpreter {
            interpreter_id: None,
            threads,
        }],
    })
}

fn render_native_only_stack(
    formatter: &mut FrameFormatter<'_>,
    stack: &FrameList,
    filters: DisplayFilters,
) -> Vec<String> {
    let mut rendered = Vec::with_capacity(stack.len());
    for frame in stack
        .iter_all()
        .filter(|frame| frame.is_native())
        .filter(|frame| !FrameFormatter::should_skip_frame_ref_with_filter(frame, filters))
    {
        rendered.push(formatter.format_frame_ref(rendered.len(), &frame));
    }
    rendered
}

pub(super) fn render_python_results(
    result: Vec<chronon::InterpreterResult>,
    opts: &DumpOptions,
    python_version: Option<PythonVersion>,
) -> RenderedDump {
    let filters = display_filters(opts);
    let mut source_provider = SourceProvider::new();
    let mut formatter = build_frame_formatter(opts, &mut source_provider, python_version);
    let interpreters = result
        .into_iter()
        .map(|interpreter| RenderedInterpreter {
            interpreter_id: Some(interpreter.interpreter_id),
            threads: interpreter
                .threads
                .into_iter()
                .map(|thread| {
                    let frames = render_python_stack(
                        &mut formatter,
                        &thread.stack,
                        thread.python_frame_locals.as_deref(),
                        filters,
                        opts.capture.locals_mode().is_some(),
                        opts.capture.locals_mode() == Some(chronon::LocalRenderMode::Verbose),
                    );
                    RenderedThread {
                        thread_id: thread.thread_id,
                        status: thread.status,
                        syscall: None,
                        frames,
                        incomplete_reason: thread.incomplete_reason,
                    }
                })
                .collect(),
        })
        .collect();

    RenderedDump { interpreters }
}

fn render_python_stack(
    formatter: &mut FrameFormatter<'_>,
    stack: &FrameList,
    all_python_locals: Option<&[chronon_unwind::FrameLocals]>,
    filters: DisplayFilters,
    show_locals: bool,
    locals_no_truncate: bool,
) -> Vec<String> {
    let visible_frame_count = stack
        .iter_all()
        .filter(|frame| !FrameFormatter::should_skip_frame_ref_with_filter(frame, filters))
        .count();
    let mut rendered = Vec::with_capacity(visible_frame_count);
    let mut python_locals_index = 0usize;

    // python_locals_index advances for every non-synthetic Python frame even
    // when --hide-importlib is about to skip it, because locals are paired 1:1
    // with non-synthetic Python frames regardless of display filters.
    for frame in stack.iter_all() {
        let mut locals_for_frame = None;
        if let Some(py_frame) = frame.as_python() {
            if !py_frame.is_synthetic() {
                locals_for_frame =
                    all_python_locals.and_then(|locals| locals.get(python_locals_index));
                python_locals_index += 1;
            }
        }

        if FrameFormatter::should_skip_frame_ref_with_filter(&frame, filters) {
            continue;
        }

        let rendered_frame = formatter.format_frame_ref_detailed(rendered.len(), &frame);
        let mut block = rendered_frame.text().to_owned();
        if show_locals {
            if let Some(frame_locals) = locals_for_frame {
                let local_lines = crate::cli::commands::dump_locals::format_frame_locals(
                    frame_locals,
                    rendered.len() + 1 == visible_frame_count,
                    locals_no_truncate,
                );
                if !local_lines.is_empty() {
                    block.push('\n');
                    if rendered_frame.has_source() {
                        block.push('\n');
                    }
                    block.push_str(&local_lines.join("\n"));
                }
            }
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

#[cfg(not(target_os = "linux"))]
pub(super) fn primary_thread_id_for_pid(_target_pid: i32) -> Option<NativeThreadId> {
    None
}
