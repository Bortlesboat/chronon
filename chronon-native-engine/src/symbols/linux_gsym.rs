use super::linux_backend::build_id_relative_path;
use super::linux_gsym_cache::BuildRequestError;
use super::{
    build_native_symbol, with_path_suffix, GsymBuildRequest, GsymCacheSession, ImageKey,
    ResolvedImage, SymbolizerWrapper, SymbolsBuilder, SymbolsRc,
};
use crate::linux::MappingBacking;
use crate::types::NativeSymbolPath;
use crate::{ModuleImageBase, SourceLocation};
use gsym::{FrameLookupOptions, LookupFrame, MappedGsym};
use gsym_cache::BuildId;
use rustc_hash::FxHashMap as HashMap;
use std::cell::{Cell, RefCell};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct BorrowedString(usize, usize);

impl BorrowedString {
    fn new(bytes: &[u8]) -> Self {
        Self(bytes.as_ptr() as usize, bytes.len())
    }
}

/// Mapped strings keep the same address until their `GsymMap` is dropped, so
/// pointer-and-length keys avoid copying them into the interning tables.
#[derive(Default)]
struct GsymFrameCache {
    names: HashMap<BorrowedString, Rc<str>>,
    paths: HashMap<(BorrowedString, BorrowedString), Rc<NativeSymbolPath>>,
}

pub(super) struct GsymMap {
    reader: MappedGsym,
    frames: RefCell<GsymFrameCache>,
    usable: Cell<bool>,
}

impl GsymMap {
    fn new(reader: MappedGsym) -> Self {
        Self {
            reader,
            frames: RefCell::default(),
            usable: Cell::new(true),
        }
    }

    pub(super) fn is_usable(&self) -> bool {
        self.usable.get()
    }

    pub(super) fn invalidate(&self) {
        self.usable.set(false);
        *self.frames.borrow_mut() = GsymFrameCache::default();
    }
}

impl GsymFrameCache {
    fn intern_name(&mut self, name: &[u8]) -> Rc<str> {
        Rc::clone(
            self.names
                .entry(BorrowedString::new(name))
                .or_insert_with(|| {
                    let name = String::from_utf8_lossy(name);
                    wholesym::samply_symbols::demangle_any(name.as_ref()).into()
                }),
        )
    }

    fn intern_path(&mut self, frame: LookupFrame<'_>) -> Option<Rc<NativeSymbolPath>> {
        if frame.directory.is_empty() && frame.basename.is_empty() {
            return None;
        }
        let key = (
            BorrowedString::new(frame.directory),
            BorrowedString::new(frame.basename),
        );
        Some(Rc::clone(self.paths.entry(key).or_insert_with(|| {
            let needs_separator = !frame.directory.is_empty()
                && !frame.basename.is_empty()
                && !frame.directory.ends_with(b"/");
            let mut path = String::with_capacity(
                frame.directory.len() + usize::from(needs_separator) + frame.basename.len(),
            );
            path.push_str(&String::from_utf8_lossy(frame.directory));
            if needs_separator {
                path.push('/');
            }
            path.push_str(&String::from_utf8_lossy(frame.basename));
            NativeSymbolPath::shared(Rc::<str>::from(path))
        })))
    }
}

fn visit_gsym_candidate_paths(
    image: &Path,
    build_id: Option<&[u8]>,
    debug_dirs: &[PathBuf],
    mut visit: impl FnMut(&Path) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let adjacent = with_path_suffix(image, ".gsym");
    visit(&adjacent)?;

    let sibling = if let Some((parent, filename)) = image.parent().zip(image.file_name()) {
        let sibling = parent
            .join(".debug")
            .join(with_path_suffix(Path::new(filename), ".gsym"));
        if sibling == adjacent {
            None
        } else {
            visit(&sibling)?;
            Some(sibling)
        }
    } else {
        None
    };
    let mut visit_root_candidate = |candidate: PathBuf| {
        if candidate == adjacent || sibling.as_deref() == Some(candidate.as_path()) {
            ControlFlow::Continue(())
        } else {
            visit(&candidate)
        }
    };

    let relative_image = image.strip_prefix("/").unwrap_or(image);
    let build_id_path = build_id.and_then(|build_id| {
        let encoded = wholesym::ElfBuildId::from_bytes(build_id).to_string();
        build_id_relative_path(&encoded, "gsym")
    });
    for root in debug_dirs {
        if let Some(path) = &build_id_path {
            visit_root_candidate(root.join(path))?;
        }
        visit_root_candidate(with_path_suffix(&root.join(relative_image), ".gsym"))?;
    }
    ControlFlow::Continue(())
}

#[cfg(test)]
pub(super) fn gsym_candidate_paths(
    image: &Path,
    build_id: Option<&[u8]>,
    debug_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let _ = visit_gsym_candidate_paths(image, build_id, debug_dirs, |path| {
        paths.push(path.to_path_buf());
        ControlFlow::Continue(())
    });
    paths
}

fn build_id_matches(actual: &[u8], expected: Option<&[u8]>) -> bool {
    match (expected, actual) {
        (Some(expected), actual) if !actual.is_empty() => actual == expected,
        _ => true,
    }
}

fn validated_gsym(reader: MappedGsym, expected_build_id: Option<&[u8]>) -> Option<Rc<GsymMap>> {
    build_id_matches(reader.build_id(), expected_build_id).then(|| Rc::new(GsymMap::new(reader)))
}

fn map_gsym(path: &Path, expected_build_id: Option<&[u8]>) -> Option<Rc<GsymMap>> {
    // SAFETY: Chronon treats installed sidecars as immutable debug artifacts.
    let reader = unsafe { MappedGsym::map(path) }.ok()?;
    validated_gsym(reader, expected_build_id)
}

fn map_cached_gsym(
    session: &GsymCacheSession,
    build_id: &BuildId,
    expected_build_id: Option<&[u8]>,
) -> Option<Rc<GsymMap>> {
    let entry = session.cache().lookup(build_id).ok()??;
    // SAFETY: cache entries are immutable and the open descriptor survives pruning.
    let reader = unsafe { MappedGsym::map_file(entry.file()) }.ok()?;
    validated_gsym(reader, expected_build_id)
}

impl SymbolizerWrapper {
    pub(super) fn ensure_gsym_map_loaded(
        &mut self,
        path: &Path,
        image_base: Option<ModuleImageBase>,
        backing: MappingBacking,
    ) -> bool {
        if let Some(state) = self.image_states.get(path) {
            if let Some(map) = state.gsym_map.get() {
                if map.is_usable() {
                    return true;
                }
                self.image_state_mut(path).gsym_map.store_failure();
                return false;
            }
            if state.gsym_map.is_attempted() {
                return false;
            }
        }

        let expected_build_id = self.expected_build_id(path, image_base, backing);
        let cache_session = self.gsym_cache.clone();
        let cache_build_id = cache_session.as_ref().and_then(|_| {
            expected_build_id
                .as_deref()
                .and_then(|bytes| BuildId::new(bytes).ok())
                .map(Arc::new)
        });
        let state = self.image_state_mut(path);
        state.gsym_build_id.clone_from(&cache_build_id);
        let started_at = Instant::now();
        let shared_symbol_maps = self.shared_symbol_maps.as_ref();
        let mut loaded_map = None;

        let _ = visit_gsym_candidate_paths(
            path,
            expected_build_id.as_deref(),
            &self.local_debug_dirs,
            |candidate| {
                let shared_key = shared_symbol_maps.and_then(|_| ImageKey::for_path(candidate));
                if let (Some(shared), Some(key)) = (shared_symbol_maps, shared_key.as_ref()) {
                    if let Some(map) = shared.take_cached_gsym(key) {
                        if build_id_matches(map.reader.build_id(), expected_build_id.as_deref()) {
                            loaded_map = Some(map);
                            return ControlFlow::Break(());
                        }
                        return ControlFlow::Continue(());
                    }
                }
                let Some(map) = map_gsym(candidate, expected_build_id.as_deref()) else {
                    return ControlFlow::Continue(());
                };
                if let (Some(shared), Some(key)) = (shared_symbol_maps, shared_key) {
                    if key.matches_path_metadata(candidate) {
                        shared.store_gsym(key, &map);
                    }
                }
                tracing::debug!(
                    target: "chronon::native::symbols",
                    module = %path.display(),
                    gsym = %candidate.display(),
                    elapsed_ms = started_at.elapsed().as_millis(),
                    "loaded GSYM sidecar"
                );
                loaded_map = Some(map);
                ControlFlow::Break(())
            },
        );

        if loaded_map.is_none() {
            if let (Some(session), Some(build_id)) = (&cache_session, &cache_build_id) {
                loaded_map =
                    shared_symbol_maps.and_then(|maps| maps.take_cached_gsym_by_build_id(build_id));
                if loaded_map.is_none() {
                    loaded_map = map_cached_gsym(session, build_id, expected_build_id.as_deref());
                    if let Some(map) = &loaded_map {
                        if let Some(shared) = shared_symbol_maps {
                            shared.store_gsym_by_build_id(Arc::clone(build_id), map);
                        }
                    }
                }
                if loaded_map.is_some() {
                    session.record_access(build_id);
                    tracing::debug!(
                        target: "chronon::native::symbols",
                        module = %path.display(),
                        elapsed_ms = started_at.elapsed().as_millis(),
                        "loaded GSYM from the Chronon cache"
                    );
                }
            }
        }

        let loaded = loaded_map.is_some();
        let state = self.image_state_mut(path);
        state.gsym_map.store_option(loaded_map);
        if !loaded {
            self.schedule_gsym_build(path, backing);
        }
        loaded
    }

    fn schedule_gsym_build(&mut self, path: &Path, backing: MappingBacking) {
        if backing != MappingBacking::Linked
            || !self
                .gsym_cache
                .as_ref()
                .is_some_and(GsymCacheSession::builds_enabled)
        {
            return;
        }
        let Some(build_id) = self
            .image_states
            .get(path)
            .and_then(|state| state.gsym_build_id.clone())
        else {
            return;
        };
        self.pending_gsym_builds
            .push_back(GsymBuildRequest::new(build_id, path.to_path_buf()));
    }

    pub(super) fn request_pending_gsym_builds(&mut self) {
        if self.pending_gsym_builds.is_empty()
            || self
                .gsym_build_retry_at
                .is_some_and(|retry_at| Instant::now() < retry_at)
        {
            return;
        }
        let Some(session) = self.gsym_cache.take() else {
            self.pending_gsym_builds.clear();
            return;
        };
        while let Some(request) = self.pending_gsym_builds.pop_front() {
            match session.request_build(request) {
                Err(BuildRequestError::Full(request)) => {
                    self.pending_gsym_builds.push_front(request);
                    break;
                }
                Err(BuildRequestError::Disconnected) => {
                    self.pending_gsym_builds.clear();
                    self.gsym_build_retry_at = None;
                    return;
                }
                Ok(()) => {}
            }
        }
        self.gsym_build_retry_at =
            (!self.pending_gsym_builds.is_empty()).then(|| Instant::now() + Duration::from_secs(1));
        self.gsym_cache = Some(session);
    }

    pub(super) fn symbolize_with_gsym(&mut self, image: &ResolvedImage) -> Option<SymbolsRc> {
        if !self.ensure_gsym_map_loaded(&image.path, Some(image.image_base), image.backing) {
            return None;
        }
        let map = Rc::clone(self.image_states.get(image.path.as_ref())?.gsym_map.get()?);
        let options = FrameLookupOptions {
            line_information: true,
            inline_frames: self.include_inlines,
        };
        let scratch = &mut self.gsym_scratch;
        let mut frame_cache = map.frames.borrow_mut();
        let mut symbols = SymbolsBuilder::default();
        let found = map
            .reader
            .for_each_frame(image.svma, options, scratch, |frame| {
                let name = frame_cache.intern_name(frame.name);
                let source = SourceLocation {
                    file: frame_cache.intern_path(frame),
                    line: (frame.line != 0).then_some(frame.line),
                    ..SourceLocation::default()
                };
                symbols.push(build_native_symbol(
                    name,
                    source,
                    &image.module_name,
                    image.module_offset,
                    image.is_python_runtime,
                ));
            });
        drop(frame_cache);
        match found {
            Ok(_) => Some(symbols.finish()),
            Err(error) => {
                map.invalidate();
                self.image_state_mut(image.path.as_ref())
                    .gsym_map
                    .store_failure();
                tracing::debug!(
                    target: "chronon::native::symbols",
                    module = %image.path.display(),
                    address = image.svma,
                    error = %error,
                    "GSYM lookup failed"
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_paths_cover_adjacent_and_debug_roots() {
        let paths = gsym_candidate_paths(
            Path::new("/usr/bin/app"),
            Some(&[0x12, 0x34, 0xab]),
            &[PathBuf::from("/symbols")],
        );
        assert_eq!(
            paths,
            [
                PathBuf::from("/usr/bin/app.gsym"),
                PathBuf::from("/usr/bin/.debug/app.gsym"),
                PathBuf::from("/symbols/.build-id/12/34ab.gsym"),
                PathBuf::from("/symbols/usr/bin/app.gsym"),
            ]
        );
    }

    #[test]
    fn suffix_is_appended_instead_of_replacing_an_extension() {
        assert_eq!(
            with_path_suffix(Path::new("libpython3.14.so.1.0"), ".gsym"),
            PathBuf::from("libpython3.14.so.1.0.gsym")
        );
        assert_eq!(
            with_path_suffix(Path::new("app"), ".gsym"),
            PathBuf::from("app.gsym")
        );
    }
}
