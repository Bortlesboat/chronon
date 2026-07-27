//! Hybrid stack merging for Python + Native profiling.
//!
//! This module merges Python stack frames with native (C/C++/Rust) stack frames
//! into a unified hybrid stack trace. We walk native frames from innermost to
//! outermost, substituting Python eval frames with actual Python frames
//! while keeping other native frames (libc, C extensions, etc.) and filtering out
//! internal Python implementation frames.
//!
//! Recognized Python eval frame patterns:
//! - Traditional: `_PyEval_EvalFrameDefault`, `PyEval_EvalFrameDefault`, `PyEval_EvalFrameEx`
//! - Python 3.14+: `_TAIL_CALL_*` (tail-call interpreter, with or without an
//!   LLVM suffix)

use crate::native::{NativeFrame, NativeStack};
use crate::stats::SampleErrorKind;
use crate::types::FrameInfo;
use chronon_process::MergeAlignmentCause;
use std::fmt::Write as _;

/// Error that can occur during stack merging.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MergeError {
    /// More Python frame groups than eval frames in native stack.
    /// This indicates the Python stack has frames that cannot be placed.
    #[error("Too many Python frame groups ({python_groups}) for eval frames ({eval_frames})")]
    TooManyPythonFrames {
        python_groups: usize,
        eval_frames: usize,
    },
    /// Fewer Python frame groups than eval frames in native stack.
    /// This indicates missing Python frames that should have been captured.
    #[error("Too few Python frame groups ({python_groups}) for eval frames ({eval_frames})")]
    TooFewPythonFrames {
        python_groups: usize,
        eval_frames: usize,
    },
}

impl MergeError {
    /// The `(python_groups, eval_frames)` pair that failed to line up.
    pub(crate) fn counts(&self) -> (usize, usize) {
        match self {
            Self::TooManyPythonFrames {
                python_groups,
                eval_frames,
            }
            | Self::TooFewPythonFrames {
                python_groups,
                eval_frames,
            } => (*python_groups, *eval_frames),
        }
    }

    pub(crate) fn error_kind(&self) -> SampleErrorKind {
        match self {
            Self::TooManyPythonFrames { .. } => SampleErrorKind::MergeTooManyPythonFrames,
            Self::TooFewPythonFrames { .. } => SampleErrorKind::MergeTooFewPythonFrames,
        }
    }
}

impl From<MergeError> for MergeAlignmentCause {
    fn from(error: MergeError) -> Self {
        match error {
            MergeError::TooManyPythonFrames {
                python_groups,
                eval_frames,
            } => MergeAlignmentCause::TooManyPythonFrames {
                python_groups,
                eval_frames,
            },
            MergeError::TooFewPythonFrames {
                python_groups,
                eval_frames,
            } => MergeAlignmentCause::TooFewPythonFrames {
                python_groups,
                eval_frames,
            },
        }
    }
}

/// A frame that can be either Python or Native.
#[derive(Debug, Clone)]
pub enum HybridFrame {
    /// A Python frame with source information
    Python(FrameInfo),

    /// A native (C/system) frame
    Native(NativeFrame),
}

impl HybridFrame {
    /// Get the function name for this frame.
    #[must_use]
    pub fn func_name(&self) -> String {
        match self {
            HybridFrame::Python(f) => f.func_name.to_string(),
            HybridFrame::Native(f) => f.func_name(),
        }
    }

    /// Get the file name for this frame.
    #[must_use]
    pub fn file_name(&self) -> String {
        match self {
            HybridFrame::Python(f) => f.file_name.to_string(),
            HybridFrame::Native(f) => f
                .symbol
                .as_ref()
                .and_then(|s| s.file.as_ref().map(std::string::ToString::to_string))
                .or_else(|| f.symbol.as_ref().map(|s| s.module.to_string()))
                .unwrap_or_else(|| "<unknown>".to_string()),
        }
    }

    /// Check if this is a Python frame.
    #[must_use]
    pub fn is_python(&self) -> bool {
        matches!(self, HybridFrame::Python(_))
    }

    /// Check if this is a native frame.
    #[must_use]
    pub fn is_native(&self) -> bool {
        matches!(self, HybridFrame::Native(_))
    }
}

/// A complete hybrid (Python + Native) stack trace.
#[derive(Debug, Clone)]
pub struct HybridStack {
    /// Stack frames from innermost (top) to outermost (bottom)
    pub frames: Vec<HybridFrame>,
}

impl HybridStack {
    /// Create a new empty hybrid stack.
    #[must_use]
    pub fn new() -> Self {
        Self { frames: Vec::new() }
    }

    /// Create a hybrid stack with the given frames.
    #[must_use]
    pub fn with_frames(frames: Vec<HybridFrame>) -> Self {
        Self { frames }
    }

    /// Iterate over frames (top to bottom).
    pub fn iter(&self) -> impl Iterator<Item = &HybridFrame> {
        self.frames.iter()
    }

    /// Iterate in flamegraph order (bottom to top).
    pub fn iter_flamegraph_order(&self) -> impl Iterator<Item = &HybridFrame> {
        self.frames.iter().rev()
    }

    /// Count Python frames.
    #[must_use]
    pub fn python_frame_count(&self) -> usize {
        self.frames.iter().filter(|f| f.is_python()).count()
    }

    /// Count native frames.
    #[must_use]
    pub fn native_frame_count(&self) -> usize {
        self.frames.iter().filter(|f| f.is_native()).count()
    }
}

impl Default for HybridStack {
    fn default() -> Self {
        Self::new()
    }
}

/// Count the number of Python frame groups based on `is_entry` boundaries.
///
/// Each group corresponds to one eval frame. The first frame starts a group,
/// and each frame with `is_entry=true` starts a new group.
#[inline]
fn is_synthetic(frame: &FrameInfo) -> bool {
    let name = frame.func_name.as_ref();
    name == "<native>" || name == "<GC>"
}

fn count_python_groups(frames: &[FrameInfo]) -> usize {
    let mut groups = 0;
    let mut first_real = true;

    for frame in frames {
        if is_synthetic(frame) {
            continue;
        }
        if first_real || frame.is_entry {
            groups += 1;
            first_real = false;
        }
    }

    groups
}

/// Count the number of eval frames in the native stack.
fn count_eval_frames(native_stack: &NativeStack) -> usize {
    native_stack
        .frames
        .iter()
        .filter(|f| f.symbol.as_ref().is_some_and(|s| s.is_eval_frame))
        .count()
}

fn print_merge_diagnostic(
    reason: &str,
    python_groups: usize,
    eval_frames: usize,
    native_stack: &NativeStack,
    python_frames: &[FrameInfo],
) {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("CHRONON_DEBUG_NATIVE_MERGE").is_some()) {
        return;
    }

    let mut native_summary = String::new();
    for (idx, frame) in native_stack.frames.iter().take(24).enumerate() {
        let symbol = frame
            .symbol
            .as_ref()
            .map(|symbol| symbol.name.as_ref())
            .unwrap_or("<unknown>");
        let _ = write!(
            &mut native_summary,
            "#{idx} {symbol} eval={} runtime={} | ",
            frame
                .symbol
                .as_ref()
                .is_some_and(|symbol| symbol.is_eval_frame),
            frame.is_python_runtime,
        );
    }

    let mut python_summary = String::new();
    for (idx, frame) in python_frames
        .iter()
        .filter(|frame| !is_synthetic(frame))
        .take(24)
        .enumerate()
    {
        let _ = write!(
            &mut python_summary,
            "#{idx} {} entry={} | ",
            frame.func_name, frame.is_entry,
        );
    }

    eprintln!(
        "chronon merge mismatch: reason={reason} python_groups={python_groups} eval_frames={eval_frames} native_frames=[{native_summary}] python_frames=[{python_summary}]"
    );
}

/// Merge Python and native frames into a hybrid stack.
///
/// This implements hybrid stack merging using `is_entry` boundaries:
/// 1. Walk native frames from top (innermost) to bottom (outermost)
/// 2. Keep ALL native frames (no filtering)
/// 3. When encountering _`PyEval_EvalFrameDefault`, substitute with Python frames
///    from current position until the next `is_entry=true` frame
///
/// The `is_entry` flag marks Python frames that immediately follow a native frame
/// (C-to-Python transition). Each _`PyEval_EvalFrameDefault` corresponds to a group
/// of Python frames bounded by `is_entry` markers.
///
/// # Arguments
/// * `python_frames` - Python stack frames (from frame walking, with `is_entry` set). Takes ownership to avoid cloning.
/// * `native_stack` - Native stack (from unwinding). Takes ownership to avoid cloning.
///
/// # Returns
/// * `Ok(())` - Successfully merged into `output`
/// * `Err((MergeError, Vec<FrameInfo>))` - Frame mismatch plus Python frames for fallback
///
/// # Errors
/// Returns `MergeError::TooManyPythonFrames` if there are more Python frame groups
/// than eval frames, or `MergeError::TooFewPythonFrames` if there are fewer.
pub fn merge_stacks_into(
    python_frames: Vec<FrameInfo>,
    native_stack: NativeStack,
    output: &mut Vec<HybridFrame>,
) -> Result<(), (MergeError, Vec<FrameInfo>)> {
    output.clear();

    // Fast path: no native frames, just wrap Python frames
    if native_stack.is_empty() {
        output.reserve(python_frames.len());
        output.extend(
            python_frames
                .into_iter()
                .filter(|frame| !is_synthetic(frame))
                .map(HybridFrame::Python),
        );
        return Ok(());
    }

    // Fast path: no Python frames, just wrap native frames (keep ALL of them)
    if python_frames.is_empty() {
        output.reserve(native_stack.len());
        output.extend(native_stack.frames.into_iter().map(HybridFrame::Native));
        return Ok(());
    }

    // Count Python groups and eval frames to validate before merging
    let python_groups = count_python_groups(&python_frames);
    let eval_frames = count_eval_frames(&native_stack);

    // If all Python frames are synthetic markers, treat as native-only.
    if python_groups == 0 {
        output.reserve(native_stack.len());
        output.extend(native_stack.frames.into_iter().map(HybridFrame::Native));
        return Ok(());
    }

    if python_groups > eval_frames {
        print_merge_diagnostic(
            "more Python groups than native eval frames",
            python_groups,
            eval_frames,
            &native_stack,
            &python_frames,
        );
        let fallback = python_frames
            .into_iter()
            .filter(|frame| !is_synthetic(frame))
            .collect();
        return Err((
            MergeError::TooManyPythonFrames {
                python_groups,
                eval_frames,
            },
            fallback,
        ));
    }

    if python_groups < eval_frames {
        print_merge_diagnostic(
            "fewer Python groups than native eval frames",
            python_groups,
            eval_frames,
            &native_stack,
            &python_frames,
        );
        let fallback = python_frames
            .into_iter()
            .filter(|frame| !is_synthetic(frame))
            .collect();
        return Err((
            MergeError::TooFewPythonFrames {
                python_groups,
                eval_frames,
            },
            fallback,
        ));
    }

    // Full merge: insert Python frames at each _PyEval_EvalFrameDefault
    // using is_entry boundaries to determine which Python frames belong to each eval frame
    output.reserve(python_frames.len() + native_stack.len());

    // Use a draining iterator so we can move Python frames instead of cloning
    let mut python_drain = python_frames
        .into_iter()
        .filter(|frame| !is_synthetic(frame))
        .peekable();

    for native_frame in native_stack.frames {
        let is_eval = native_frame
            .symbol
            .as_ref()
            .is_some_and(|s| s.is_eval_frame);

        if is_eval {
            // Insert Python frames until we hit the next is_entry=true frame
            // The first Python frame for this eval may or may not have is_entry=true
            // (depends on whether there was a native frame before it in the Python walk)

            // First, add the current Python frame (if any)
            if let Some(pf) = python_drain.next() {
                output.push(HybridFrame::Python(pf));

                // Then add subsequent frames until we hit one with is_entry=true
                // (which belongs to the NEXT eval frame)
                while let Some(next_pf) = python_drain.peek() {
                    if next_pf.is_entry {
                        // This frame belongs to the next eval frame, stop here
                        break;
                    }
                    // Safe: peek() returned Some, so next() must also return Some
                    if let Some(pf) = python_drain.next() {
                        output.push(HybridFrame::Python(pf));
                    }
                }
            }
            // Don't add the eval frame itself - it's replaced by Python frames
            continue;
        }

        // Keep ALL native frames (no filtering)
        output.push(HybridFrame::Native(native_frame));
    }

    Ok(())
}

/// Merge Python and native frames into a newly allocated hybrid stack.
///
/// For hot paths, prefer [`merge_stacks_into`] with a reusable buffer.
///
/// # Errors
/// Returns the merge error and filtered Python frames when Python/native group
/// alignment fails. The returned frames can be used for Python-only fallback.
pub fn merge_stacks(
    python_frames: Vec<FrameInfo>,
    native_stack: NativeStack,
) -> Result<HybridStack, (MergeError, Vec<FrameInfo>)> {
    let mut output = Vec::with_capacity(python_frames.len() + native_stack.len());
    merge_stacks_into(python_frames, native_stack, &mut output)?;
    Ok(HybridStack::with_frames(output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{NativeSymbol, NativeSymbolFlags, SourceLocation};
    use crate::types::LocationInfo;
    use std::rc::Rc;

    const EVAL_FRAME_SYMBOLS: &[&str] = &[
        "_PyEval_EvalFrameDefault",
        "PyEval_EvalFrameDefault",
        "PyEval_EvalFrameEx",
    ];

    fn is_eval_frame(func_name: &str) -> bool {
        if EVAL_FRAME_SYMBOLS.iter().any(|sym| func_name.contains(sym)) {
            return true;
        }
        func_name.starts_with("_TAIL_CALL_") || func_name.starts_with("TAIL_CALL_")
    }

    fn make_python_frame(name: &str, file: &str, line: i32) -> FrameInfo {
        make_python_frame_with_entry(name, file, line, false)
    }

    fn make_python_frame_with_entry(
        name: &str,
        file: &str,
        line: i32,
        is_entry: bool,
    ) -> FrameInfo {
        // File paths are short; index+1 fits in u16
        let basename_start = chronon_process::basename_start(file);
        FrameInfo {
            file_name: Rc::from(file),
            location: LocationInfo {
                lineno: line,
                end_lineno: line,
                column: 0,
                end_column: 0,
            },
            func_name: Rc::from(name),
            opcode: None,
            is_entry,
            basename_start,
        }
    }

    fn make_native_frame(name: &str, is_python_runtime: bool) -> NativeFrame {
        let is_eval = is_eval_frame(name);
        NativeFrame {
            pc: 0x1000,
            sp: 0x7fff_0000,
            symbol: Some(
                NativeSymbol::with_flags(
                    name,
                    SourceLocation::default(),
                    "test.so",
                    0,
                    NativeSymbolFlags {
                        is_eval_frame: is_eval,
                        ..Default::default()
                    },
                )
                .into(),
            ),
            is_python_runtime,
        }
    }

    #[test]
    fn test_is_eval_frame() {
        // Traditional eval frame symbols
        assert!(is_eval_frame("_PyEval_EvalFrameDefault"));
        assert!(is_eval_frame("PyEval_EvalFrameDefault"));
        assert!(is_eval_frame("PyEval_EvalFrameEx"));
        assert!(is_eval_frame("something_PyEval_EvalFrameDefault_suffix"));
        assert!(!is_eval_frame("PyEval_GetFrame"));
        assert!(!is_eval_frame("malloc"));

        // Python 3.14 tail call interpreter LLVM-generated functions
        assert!(is_eval_frame(
            "_TAIL_CALL_INSTRUMENTED_CALL.llvm.10282351651392433962"
        ));
        assert!(is_eval_frame("_TAIL_CALL_POP_TOP.llvm.123456789"));
        assert!(is_eval_frame("_TAIL_CALL_BINARY_OP.llvm.9876543210"));
        assert!(is_eval_frame("TAIL_CALL_CALL.llvm.9000656869750701268"));

        // Python 3.15 emits the tail-call opcode symbols without an LLVM suffix.
        assert!(is_eval_frame("_TAIL_CALL_RESUME"));
        assert!(is_eval_frame("TAIL_CALL_CALL"));
        // Regular function that happens to have .llvm. but not _TAIL_CALL_ prefix
        assert!(!is_eval_frame("some_function.llvm.123"));
    }

    #[test]
    fn test_is_eval_frame_compiler_suffixes() {
        // GCC/Clang hot/cold splitting (Python 3.13 deadsnakes uses this heavily)
        assert!(is_eval_frame("_PyEval_EvalFrameDefault.cold"));
        assert!(is_eval_frame("PyEval_EvalFrameDefault.cold"));
        assert!(is_eval_frame("PyEval_EvalFrameEx.cold"));

        // LTO (Link-Time Optimization) variants
        assert!(is_eval_frame("_PyEval_EvalFrameDefault.lto_priv.0"));
        assert!(is_eval_frame(
            "_PyEval_EvalFrameDefault.lto_priv.1.lto_priv.0"
        ));

        // GCC function cloning suffixes
        assert!(is_eval_frame("_PyEval_EvalFrameDefault.isra.0"));
        assert!(is_eval_frame("_PyEval_EvalFrameDefault.constprop.0"));
        assert!(is_eval_frame("_PyEval_EvalFrameDefault.part.0"));

        // Combined suffixes (GCC can chain these)
        assert!(is_eval_frame("_PyEval_EvalFrameDefault.constprop.0.cold"));
        assert!(is_eval_frame("_PyEval_EvalFrameDefault.isra.0.cold"));

        // Ensure unrelated functions with similar suffixes don't match
        assert!(!is_eval_frame("some_other_function.cold"));
        assert!(!is_eval_frame("PyEval_GetFrame.cold"));
    }

    #[test]
    fn test_merge_stacks_simple() {
        let python_frames = vec![
            make_python_frame("my_python_func", "test.py", 10),
            make_python_frame("<module>", "test.py", 1),
        ];

        let native_frames = vec![
            make_native_frame("some_c_func", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];

        let native_stack = NativeStack::complete(native_frames);
        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Expected: some_c_func, my_python_func, <module>, main
        // (_PyEval_EvalFrameDefault is replaced with Python frames)
        assert_eq!(hybrid.frames.len(), 4);
        assert!(hybrid.frames[0].is_native()); // some_c_func
        assert!(hybrid.frames[1].is_python()); // my_python_func
        assert!(hybrid.frames[2].is_python()); // <module>
        assert!(hybrid.frames[3].is_native()); // main
    }

    #[test]
    fn test_merge_stacks_no_native() {
        let python_frames = vec![make_python_frame("func", "test.py", 10)];
        let native_stack = NativeStack::new();

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        assert_eq!(hybrid.frames.len(), 1);
        assert!(hybrid.frames[0].is_python());
    }

    #[test]
    fn test_merge_stacks_no_python() {
        let python_frames: Vec<FrameInfo> = vec![];
        let native_frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        assert_eq!(hybrid.frames.len(), 2);
        assert!(hybrid.frames[0].is_native());
        assert!(hybrid.frames[1].is_native());
    }

    #[test]
    fn test_hybrid_frame_native_file_name_module_fallback() {
        // Native frame without file falls back to module name
        let frame = HybridFrame::Native(make_native_frame("malloc", false));
        assert_eq!(frame.file_name(), "test.so");
    }

    #[test]
    fn test_hybrid_frame_native_file_name_unknown() {
        // Native frame without symbol returns "<unknown>"
        let native = NativeFrame {
            pc: 0x1000,
            sp: 0x7fff_0000,
            symbol: None,
            is_python_runtime: false,
        };
        let frame = HybridFrame::Native(native);
        assert_eq!(frame.file_name(), "<unknown>");
    }

    #[test]
    fn test_hybrid_stack_iter_order() {
        // Stack is stored top to bottom (innermost to outermost)
        let frames = vec![
            HybridFrame::Python(make_python_frame("inner", "a.py", 1)),
            HybridFrame::Python(make_python_frame("middle", "a.py", 2)),
            HybridFrame::Python(make_python_frame("outer", "a.py", 3)),
        ];
        let stack = HybridStack::with_frames(frames);

        let names: Vec<_> = stack.iter().map(HybridFrame::func_name).collect();
        assert_eq!(names, vec!["inner", "middle", "outer"]);
    }

    #[test]
    fn test_hybrid_stack_iter_flamegraph_order() {
        // Flamegraph order is bottom to top (reversed for flame graph visualization)
        let frames = vec![
            HybridFrame::Python(make_python_frame("inner", "a.py", 1)),
            HybridFrame::Python(make_python_frame("middle", "a.py", 2)),
            HybridFrame::Python(make_python_frame("outer", "a.py", 3)),
        ];
        let stack = HybridStack::with_frames(frames);

        let names: Vec<_> = stack
            .iter_flamegraph_order()
            .map(HybridFrame::func_name)
            .collect();
        assert_eq!(names, vec!["outer", "middle", "inner"]);
    }

    #[test]
    fn test_merge_stacks_single_group_multiple_frames_succeeds() {
        // 4 Python frames all in one group (no is_entry), 1 eval frame - should succeed
        let python_frames = vec![
            make_python_frame("func1", "test.py", 10),
            make_python_frame("func2", "test.py", 20),
            make_python_frame("func3", "test.py", 30),
            make_python_frame("<module>", "test.py", 1),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Expected: func1, func2, func3, <module>, main
        // All 4 Python frames should be inserted at the single eval frame
        assert_eq!(hybrid.python_frame_count(), 4);
        assert_eq!(hybrid.native_frame_count(), 1); // main
        assert_eq!(hybrid.frames.len(), 5);

        // Verify order
        assert!(hybrid.frames[0].is_python()); // func1
        assert!(hybrid.frames[1].is_python()); // func2
        assert!(hybrid.frames[2].is_python()); // func3
        assert!(hybrid.frames[3].is_python()); // <module>
        assert!(hybrid.frames[4].is_native()); // main
        assert_eq!(hybrid.frames[4].func_name(), "main");
    }

    #[test]
    fn test_merge_stacks_too_many_python_groups_errors() {
        // 2 Python frame groups but only 1 eval frame - should error
        let python_frames = vec![
            FrameInfo::synthetic("<native>"),
            make_python_frame("func1", "test.py", 10),
            make_python_frame_with_entry("func2", "test.py", 20, true), // Second group starts
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let result = merge_stacks(python_frames, native_stack);

        let (error, fallback) = result.unwrap_err();
        assert_eq!(
            error,
            MergeError::TooManyPythonFrames {
                python_groups: 2,
                eval_frames: 1,
            }
        );
        assert_eq!(fallback.len(), 2);
        assert!(fallback.iter().all(|frame| !frame.is_synthetic()));
    }

    #[test]
    fn test_merge_stacks_fewer_python_groups_than_eval_frames_errors() {
        // 1 Python frame group but 3 eval frames - should error
        let python_frames = vec![make_python_frame("only_func", "test.py", 10)];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("c_callback", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("another_callback", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let result = merge_stacks(python_frames, native_stack);

        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().0,
            MergeError::TooFewPythonFrames {
                python_groups: 1,
                eval_frames: 3,
            }
        );
    }

    #[test]
    fn test_merge_stacks_zero_python_frames_multiple_eval_frames() {
        // 0 Python frames, multiple eval frames - fast path, keeps all native
        let python_frames: Vec<FrameInfo> = vec![];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("c_func", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Fast path: no Python frames, all native frames kept
        // Note: This is the fast path - it keeps ALL native frames including eval frames
        assert_eq!(hybrid.native_frame_count(), 4);
        assert_eq!(hybrid.frames.len(), 4);
    }

    #[test]
    fn test_merge_stacks_multiple_eval_with_is_entry_boundaries() {
        // Multiple eval frames with proper is_entry boundaries
        // This simulates: C -> Python(3 frames) -> C callback -> Python(2 frames)
        let python_frames = vec![
            make_python_frame_with_entry("py_func1", "a.py", 10, true), // Entry from first eval
            make_python_frame_with_entry("py_func2", "a.py", 20, false),
            make_python_frame_with_entry("py_func3", "a.py", 30, false),
            make_python_frame_with_entry("py_callback", "b.py", 100, true), // Entry from second eval
            make_python_frame_with_entry("py_inner", "b.py", 110, false),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true), // First eval
            make_native_frame("c_callback", false),
            make_native_frame("_PyEval_EvalFrameDefault", true), // Second eval
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Expected order:
        // py_func1, py_func2, py_func3, c_callback, py_callback, py_inner, main
        assert_eq!(hybrid.frames.len(), 7);
        assert_eq!(hybrid.python_frame_count(), 5);
        assert_eq!(hybrid.native_frame_count(), 2);

        // First group of Python frames (first eval)
        assert_eq!(hybrid.frames[0].func_name(), "py_func1");
        assert_eq!(hybrid.frames[1].func_name(), "py_func2");
        assert_eq!(hybrid.frames[2].func_name(), "py_func3");

        // C callback
        assert_eq!(hybrid.frames[3].func_name(), "c_callback");

        // Second group of Python frames (second eval)
        assert_eq!(hybrid.frames[4].func_name(), "py_callback");
        assert_eq!(hybrid.frames[5].func_name(), "py_inner");

        // Main
        assert_eq!(hybrid.frames[6].func_name(), "main");
    }

    #[test]
    fn test_merge_stacks_filters_synthetic_native_marker() {
        // <native> synthetic frames should be filtered out
        let python_frames = vec![
            make_python_frame("real_func", "test.py", 10),
            make_python_frame("<native>", "", 0), // Synthetic marker - should be removed
            make_python_frame("another_func", "test.py", 20),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // <native> should be filtered out
        assert_eq!(hybrid.python_frame_count(), 2);
        for frame in &hybrid.frames {
            if frame.is_python() {
                assert_ne!(frame.func_name(), "<native>");
            }
        }
    }

    #[test]
    fn test_merge_stacks_filters_synthetic_gc_marker() {
        // <GC> synthetic frames should be filtered out
        let python_frames = vec![
            make_python_frame("real_func", "test.py", 10),
            make_python_frame("<GC>", "", 0), // GC marker - should be removed
            make_python_frame("another_func", "test.py", 20),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // <GC> should be filtered out
        assert_eq!(hybrid.python_frame_count(), 2);
        for frame in &hybrid.frames {
            if frame.is_python() {
                assert_ne!(frame.func_name(), "<GC>");
            }
        }
    }

    #[test]
    fn test_merge_stacks_only_synthetic_python_is_native_only() {
        // Synthetic markers should be ignored completely, yielding native-only stack.
        let python_frames = vec![
            make_python_frame("<native>", "", 0),
            make_python_frame("<GC>", "", 0),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Native-only fast path after synthetic filtering.
        assert_eq!(hybrid.python_frame_count(), 0);
        assert_eq!(hybrid.native_frame_count(), 2);
        assert_eq!(hybrid.frames[0].func_name(), "_PyEval_EvalFrameDefault");
        assert_eq!(hybrid.frames[1].func_name(), "main");
    }

    #[test]
    fn test_merge_stacks_tail_call_interpreter() {
        // Python 3.14 uses _TAIL_CALL_*.llvm.* patterns
        let python_frames = vec![
            make_python_frame("func1", "test.py", 10),
            make_python_frame("func2", "test.py", 20),
        ];

        let native_frames = vec![
            make_native_frame("_TAIL_CALL_BINARY_OP.llvm.1234567890", true),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // Tail call frame should be replaced with Python frames
        assert_eq!(hybrid.python_frame_count(), 2);
        assert_eq!(hybrid.native_frame_count(), 1); // only main
        assert_eq!(hybrid.frames[0].func_name(), "func1");
        assert_eq!(hybrid.frames[1].func_name(), "func2");
        assert_eq!(hybrid.frames[2].func_name(), "main");
    }

    #[test]
    fn test_merge_stacks_python_groups_without_eval_frames_error() {
        // When there are Python frames but no eval frames, should error
        let python_frames = vec![
            make_python_frame("func1", "test.py", 10),
            make_python_frame("func2", "test.py", 20),
        ];

        let native_frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("some_c_func", false),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let result = merge_stacks(python_frames, native_stack);

        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().0,
            MergeError::TooManyPythonFrames {
                python_groups: 1,
                eval_frames: 0,
            }
        );
    }

    #[test]
    fn test_merge_stacks_eval_frame_at_different_positions() {
        // Test eval frame at start, middle, and end of native stack
        let python_frames = vec![make_python_frame("py_func", "test.py", 10)];

        // Eval at start
        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("malloc", false),
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);
        let hybrid = merge_stacks(python_frames.clone(), native_stack).unwrap();
        assert_eq!(hybrid.frames[0].func_name(), "py_func");
        assert_eq!(hybrid.frames[1].func_name(), "malloc");

        // Eval at end
        let python_frames = vec![make_python_frame("py_func", "test.py", 10)];
        let native_frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("main", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
        ];
        let native_stack = NativeStack::complete(native_frames);
        let hybrid = merge_stacks(python_frames, native_stack).unwrap();
        assert_eq!(hybrid.frames[0].func_name(), "malloc");
        assert_eq!(hybrid.frames[1].func_name(), "main");
        assert_eq!(hybrid.frames[2].func_name(), "py_func");
    }

    #[test]
    fn test_merge_stacks_consecutive_eval_frames() {
        // Multiple consecutive eval frames (rare but possible)
        let python_frames = vec![
            make_python_frame("func1", "a.py", 10),
            make_python_frame_with_entry("func2", "b.py", 20, true),
        ];

        let native_frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("_PyEval_EvalFrameDefault", true), // Consecutive
            make_native_frame("main", false),
        ];
        let native_stack = NativeStack::complete(native_frames);

        let hybrid = merge_stacks(python_frames, native_stack).unwrap();

        // func1 goes with first eval, func2 with second eval
        assert_eq!(hybrid.frames.len(), 3);
        assert_eq!(hybrid.frames[0].func_name(), "func1");
        assert_eq!(hybrid.frames[1].func_name(), "func2");
        assert_eq!(hybrid.frames[2].func_name(), "main");
    }

    #[test]
    fn test_count_python_groups() {
        // Empty frames = 0 groups
        assert_eq!(count_python_groups(&[]), 0);

        // Single frame = 1 group
        let frames = vec![make_python_frame("f1", "a.py", 1)];
        assert_eq!(count_python_groups(&frames), 1);

        // Multiple frames, no is_entry = 1 group
        let frames = vec![
            make_python_frame("f1", "a.py", 1),
            make_python_frame("f2", "a.py", 2),
            make_python_frame("f3", "a.py", 3),
        ];
        assert_eq!(count_python_groups(&frames), 1);

        // Multiple frames with is_entry = multiple groups
        let frames = vec![
            make_python_frame_with_entry("f1", "a.py", 1, true),
            make_python_frame_with_entry("f2", "a.py", 2, false),
            make_python_frame_with_entry("f3", "a.py", 3, true), // New group
            make_python_frame_with_entry("f4", "a.py", 4, false),
        ];
        assert_eq!(count_python_groups(&frames), 2);

        // First frame's is_entry doesn't add extra group
        let frames = vec![
            make_python_frame_with_entry("f1", "a.py", 1, true),
            make_python_frame_with_entry("f2", "a.py", 2, true),
            make_python_frame_with_entry("f3", "a.py", 3, true),
        ];
        assert_eq!(count_python_groups(&frames), 3);
    }

    #[test]
    fn test_count_eval_frames() {
        // Empty stack = 0 eval frames
        let stack = NativeStack::new();
        assert_eq!(count_eval_frames(&stack), 0);

        // No eval frames
        let frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("main", false),
        ];
        let stack = NativeStack::complete(frames);
        assert_eq!(count_eval_frames(&stack), 0);

        // One eval frame
        let frames = vec![
            make_native_frame("malloc", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let stack = NativeStack::complete(frames);
        assert_eq!(count_eval_frames(&stack), 1);

        // Multiple eval frames
        let frames = vec![
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("c_callback", false),
            make_native_frame("_PyEval_EvalFrameDefault", true),
            make_native_frame("main", false),
        ];
        let stack = NativeStack::complete(frames);
        assert_eq!(count_eval_frames(&stack), 2);
    }
}
