//! Shared frame metadata and interning for structured collectors.

use std::io;
use std::rc::Rc;

use chronon_process::NativeFrame;
use chronon_process::{FrameInfo, FrameRef};

use super::frame_key::{intern_frame, FrameKeyRef, FrameKeyTable, StringHashCache};

#[derive(Clone, Copy)]
/// Select whether synthetic Python frames retain their placeholder filename.
pub(super) struct PythonFramePolicy {
    pub(super) drop_synthetic_file: bool,
}

/// Format-neutral metadata retained for an interned frame.
///
/// Basename offsets are byte offsets into their matching UTF-8 strings.
/// Resolved native frames use the source file when present and fall back to the
/// module. Oversized native positions are stored as missing.
pub(super) struct FrameMetadata<K> {
    pub(super) name: Rc<str>,
    pub(super) file: Option<Rc<str>>,
    pub(super) module: Option<Rc<str>>,
    pub(super) file_basename_start: usize,
    pub(super) module_basename_start: usize,
    pub(super) line: Option<i32>,
    pub(super) col: Option<i32>,
    pub(super) offset: Option<u64>,
    #[cfg_attr(not(feature = "chrometrace"), allow(dead_code))]
    pub(super) kind: K,
}

/// A content-keyed frame table shared by structured output collectors.
pub(super) struct FrameInternTable<K: Copy> {
    cache: FrameKeyTable,
    string_hashes: StringHashCache,
    frames: Vec<FrameMetadata<K>>,
    python_kind: K,
    native_kind: K,
    python_policy: PythonFramePolicy,
}

impl<K: Copy> FrameInternTable<K> {
    pub(super) fn new(python_kind: K, native_kind: K, python_policy: PythonFramePolicy) -> Self {
        Self {
            cache: FrameKeyTable::new(),
            string_hashes: StringHashCache::default(),
            frames: Vec::with_capacity(256),
            python_kind,
            native_kind,
            python_policy,
        }
    }

    pub(super) fn frames(&self) -> &[FrameMetadata<K>] {
        &self.frames
    }

    #[cfg(feature = "chrometrace")]
    /// Append a synthetic frame that must remain distinct from cached frames.
    pub(super) fn push_uncached(&mut self, frame: FrameMetadata<K>) -> io::Result<u32> {
        let idx = frame_index(self.frames.len())?;
        self.frames.push(frame);
        Ok(idx)
    }

    #[inline]
    pub(super) fn intern_ref(&mut self, frame: FrameRef<'_>) -> io::Result<u32> {
        match frame {
            FrameRef::Python(frame) => self.intern_python(frame),
            FrameRef::Native(frame) => self.intern_native(frame),
        }
    }

    #[inline]
    fn intern_python(&mut self, frame: &FrameInfo) -> io::Result<u32> {
        let frames = &mut self.frames;
        let next_idx = frame_index(frames.len())?;
        let kind = self.python_kind;
        let policy = self.python_policy;
        Ok(intern_frame(
            &mut self.cache,
            &mut self.string_hashes,
            &FrameKeyRef::from_python(frame),
            || {
                let (file, file_basename_start) =
                    if policy.drop_synthetic_file && frame.is_synthetic() {
                        (None, 0)
                    } else {
                        (Some(frame.file_name.clone()), frame.basename_start())
                    };
                frames.push(FrameMetadata {
                    name: frame.func_name.clone(),
                    file,
                    module: None,
                    file_basename_start,
                    module_basename_start: 0,
                    line: frame.location.line(),
                    col: frame.location.column(),
                    offset: None,
                    kind,
                });
                next_idx
            },
        ))
    }

    #[inline]
    fn intern_native(&mut self, frame: &NativeFrame) -> io::Result<u32> {
        let frames = &mut self.frames;
        let next_idx = frame_index(frames.len())?;
        let kind = self.native_kind;
        let key = FrameKeyRef::from_native_frame(frame);
        Ok(intern_frame(
            &mut self.cache,
            &mut self.string_hashes,
            &key,
            || {
                let metadata = match frame.symbol() {
                    Some(symbol) => {
                        let module = Rc::clone(symbol.module_rc());
                        let (file, file_basename_start) = match symbol.file_rc() {
                            Some(file) => (Some(Rc::clone(file)), symbol.file_basename_start()),
                            None => (Some(Rc::clone(&module)), symbol.module_basename_start()),
                        };
                        FrameMetadata {
                            name: symbol.name.clone(),
                            file,
                            module: Some(module),
                            file_basename_start,
                            module_basename_start: symbol.module_basename_start(),
                            line: symbol.line().and_then(|line| i32::try_from(line).ok()),
                            col: symbol
                                .column()
                                .and_then(|column| i32::try_from(column).ok()),
                            offset: Some(symbol.offset),
                            kind,
                        }
                    }
                    None => {
                        let module = frame.module_rc().cloned();
                        FrameMetadata {
                            name: Rc::from(FrameRef::Native(frame).display_name().as_ref()),
                            file: module.clone(),
                            module,
                            file_basename_start: 0,
                            module_basename_start: 0,
                            line: None,
                            col: None,
                            offset: frame.module_offset(),
                            kind,
                        }
                    }
                };
                frames.push(metadata);
                next_idx
            },
        ))
    }
}

fn frame_index(len: usize) -> io::Result<u32> {
    u32::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame count exceeds u32"))
}
