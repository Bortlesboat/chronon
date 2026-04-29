//! Shared opcode-frame expansion for collectors.
//!
//! When `--opcodes` is enabled, each Python frame carrying a bytecode opcode
//! gets a synthetic companion frame (e.g. `opcode:LOAD_FAST`) inserted
//! adjacent to it.  The [`OpcodeLabels`] struct pre-allocates the 256 label
//! strings so the per-sample cost is just an extra branch per frame in the
//! iterator — zero heap allocation.

use std::rc::Rc;

use chronon_unwind::types::frame::{FrameInfo, LocationInfo, SYNTHETIC_FILENAME};
use chronon_unwind::types::FrameRef;

/// Opcode-to-name lookup table (256 slots, one per possible bytecode).
pub type OpcodeNameTable = [Option<&'static str>; 256];

const SYNTHETIC_LOCATION: LocationInfo = LocationInfo {
    lineno: -1,
    end_lineno: -1,
    column: -1,
    end_column: -1,
};

/// Pre-allocated opcode frame templates for a specific Python version.
///
/// Each slot holds a synthetic [`FrameInfo`] whose `func_name` is
/// `opcode:<NAME>` (resolved) or `opcode:<N>` (numeric fallback).
/// Templates share `Rc<str>` pointers so repeated stacks produce identical
/// pointer hashes in [`super::stacks::PointerHashedCounts`].
#[derive(Clone)]
pub struct OpcodeLabels {
    templates: [FrameInfo; 256],
}

impl OpcodeLabels {
    /// Build labels from a name table (typically from `opcode_names::opcode_table()`).
    pub fn new(names: &OpcodeNameTable) -> Self {
        let labels: [Rc<str>; 256] = std::array::from_fn(|i| {
            Rc::from(match names[i] {
                Some(name) => format!("opcode:{name}"),
                None => format!("opcode:{i}"),
            })
        });

        let synthetic_file: Rc<str> = SYNTHETIC_FILENAME.into();

        let templates: [FrameInfo; 256] = std::array::from_fn(|i| FrameInfo {
            file_name: synthetic_file.clone(),
            location: SYNTHETIC_LOCATION,
            func_name: labels[i].clone(),
            opcode: None,
            is_entry: false,
            basename_start: 0,
        });

        Self { templates }
    }

    /// Return the synthetic opcode frame template for the given opcode.
    #[inline]
    fn template(&self, opcode: u8) -> &FrameInfo {
        &self.templates[opcode as usize]
    }

    /// Wrap a stack-order (top-to-bottom) iterator to insert synthetic opcode
    /// frames.  The synthetic frame appears *before* the frame it annotates.
    #[inline]
    pub fn expand_stack<'a, I>(&'a self, iter: I) -> OpcodeExpandIter<'a, I>
    where
        I: Iterator<Item = FrameRef<'a>>,
    {
        OpcodeExpandIter {
            inner: iter,
            labels: self,
            pending: None,
            synthetic_first: true,
        }
    }

    /// Wrap a flamegraph-order (bottom-to-top) iterator to insert synthetic
    /// opcode frames.  The synthetic frame appears *after* the frame it
    /// annotates.
    #[inline]
    pub fn expand_flamegraph<'a, I>(&'a self, iter: I) -> OpcodeExpandIter<'a, I>
    where
        I: Iterator<Item = FrameRef<'a>>,
    {
        OpcodeExpandIter {
            inner: iter,
            labels: self,
            pending: None,
            synthetic_first: false,
        }
    }
}

/// Zero-allocation iterator adapter that inserts synthetic opcode frames.
///
/// When `synthetic_first` is true (stack order), the synthetic frame is
/// yielded before the real frame.  When false (flamegraph order), the
/// real frame is yielded first.
pub struct OpcodeExpandIter<'a, I> {
    inner: I,
    labels: &'a OpcodeLabels,
    pending: Option<FrameRef<'a>>,
    synthetic_first: bool,
}

impl<'a, I> Iterator for OpcodeExpandIter<'a, I>
where
    I: Iterator<Item = FrameRef<'a>>,
{
    type Item = FrameRef<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(pending) = self.pending.take() {
            return Some(pending);
        }

        let frame_ref = self.inner.next()?;
        if let FrameRef::Python(pf) = frame_ref {
            if let Some(opcode) = pf.opcode {
                let synthetic = FrameRef::Python(self.labels.template(opcode));
                return if self.synthetic_first {
                    self.pending = Some(FrameRef::Python(pf));
                    Some(synthetic)
                } else {
                    self.pending = Some(synthetic);
                    Some(FrameRef::Python(pf))
                };
            }
        }
        Some(frame_ref)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_unwind::native::{HybridFrame, HybridStack, NativeFrame, NativeSymbol};
    use chronon_unwind::types::FrameList;

    fn name_table() -> OpcodeNameTable {
        let mut t: OpcodeNameTable = [None; 256];
        t[85] = Some("LOAD_FAST");
        t[128] = Some("RESUME");
        t[149] = Some("RESUME");
        t
    }

    fn python_frame(func: &str, opcode: Option<u8>) -> FrameInfo {
        FrameInfo::new(
            "test_script.py",
            LocationInfo {
                lineno: 10,
                end_lineno: 10,
                column: 0,
                end_column: 0,
            },
            func,
            opcode,
            false,
        )
    }

    fn native_frame(name: &str) -> NativeFrame {
        NativeFrame {
            pc: 0x1234,
            sp: 0,
            symbol: Some(NativeSymbol {
                name: name.into(),
                module: "libexample.so".into(),
                file: None,
                line: None,
                column: None,
                function_start_line: None,
                function_start_column: None,
                module_basename_start: 0,
                file_basename_start: 0,
                offset: 0,
                is_eval_frame: false,
                should_ignore: false,
            }),
            is_python_runtime: false,
        }
    }

    fn names_stack(labels: &OpcodeLabels, frame_list: &FrameList) -> Vec<String> {
        labels
            .expand_stack(frame_list.iter_all())
            .map(|f| f.func_name().to_string())
            .collect()
    }

    fn names_flamegraph(labels: &OpcodeLabels, frame_list: &FrameList) -> Vec<String> {
        labels
            .expand_flamegraph(frame_list.iter_all_flamegraph_order())
            .map(|f| f.func_name().to_string())
            .collect()
    }

    #[test]
    fn expands_python_only_stacks_in_stack_order() {
        let labels = OpcodeLabels::new(&name_table());
        let frames = FrameList::owned(vec![
            python_frame("inner", Some(85)),
            python_frame("outer", Some(149)),
        ]);

        assert_eq!(
            names_stack(&labels, &frames),
            vec!["opcode:LOAD_FAST", "inner", "opcode:RESUME", "outer",]
        );
    }

    #[test]
    fn expands_in_flamegraph_order() {
        let labels = OpcodeLabels::new(&name_table());
        let frames = FrameList::owned(vec![
            python_frame("inner", Some(85)),
            python_frame("outer", Some(149)),
        ]);

        // Flamegraph order reverses the stack; synthetic follows its frame.
        assert_eq!(
            names_flamegraph(&labels, &frames),
            vec!["outer", "opcode:RESUME", "inner", "opcode:LOAD_FAST",]
        );
    }

    #[test]
    fn expands_hybrid_stacks_without_reordering_native_frames() {
        let labels = OpcodeLabels::new(&name_table());
        let frames = FrameList::from_hybrid(HybridStack::with_frames(vec![
            HybridFrame::Python(python_frame("inner", Some(85))),
            HybridFrame::Native(native_frame("c_extension")),
            HybridFrame::Python(python_frame("outer", Some(128))),
        ]));

        assert_eq!(
            names_stack(&labels, &frames),
            vec![
                "opcode:LOAD_FAST",
                "inner",
                "c_extension",
                "opcode:RESUME",
                "outer",
            ]
        );
    }

    #[test]
    fn falls_back_to_numeric_names_for_unknown_opcode_slots() {
        let labels = OpcodeLabels::new(&name_table());
        let frames = FrameList::owned(vec![python_frame("inner", Some(150))]);

        assert_eq!(names_stack(&labels, &frames), vec!["opcode:150", "inner"]);
    }

    #[test]
    fn passes_through_when_stack_has_no_opcodes() {
        let labels = OpcodeLabels::new(&name_table());
        let frames = FrameList::owned(vec![
            python_frame("inner", None),
            python_frame("outer", None),
        ]);

        assert_eq!(names_stack(&labels, &frames), vec!["inner", "outer"]);
    }

    #[test]
    fn templates_share_rc_pointers_across_calls() {
        let labels = OpcodeLabels::new(&name_table());
        let frames = FrameList::owned(vec![python_frame("f", Some(85))]);

        let opcode_ptr = |fl: &FrameList| {
            labels
                .expand_stack(fl.iter_all())
                .find_map(|f| match f {
                    FrameRef::Python(pf) if pf.func_name.starts_with("opcode:") => {
                        Some(pf.func_name.as_ptr())
                    }
                    _ => None,
                })
                .unwrap()
        };

        assert_eq!(
            opcode_ptr(&frames),
            opcode_ptr(&frames),
            "opcode labels should share Rc pointers"
        );
    }
}
