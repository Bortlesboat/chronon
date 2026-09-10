use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use crate::common::PythonFixture;

const MARKER_PY_CALLBACK: &str = "line_marker:py_callback";
const MARKER_SINGLE_THREAD_MODULE: &str = "line_marker:single_thread_module";
const MARKER_MIXED_THREADS_MODULE: &str = "line_marker:mixed_threads_module";
const MARKER_RUST_ENTRY: &str = "line_marker:rust_entry";
const MARKER_RUST_MIDDLE: &str = "line_marker:rust_middle";
const MARKER_RUST_LEAF_LOOP_START: &str = "line_marker:rust_leaf_loop_start";
const MARKER_RUST_LEAF_LOOP_END: &str = "line_marker:rust_leaf_loop_end";
const MARKER_RUST_NATIVE_LEAF_LOOP_START: &str = "line_marker:rust_native_leaf_loop_start";
const MARKER_RUST_NATIVE_LEAF_LOOP_END: &str = "line_marker:rust_native_leaf_loop_end";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Stack shape produced by the Rust and Python fixture.
pub(crate) enum RustHybridScenario {
    /// Python enters Rust and calls back into Python on one thread.
    SingleThread,
    /// Rust creates separate hybrid and native-only worker threads.
    MixedThreads,
}

impl RustHybridScenario {
    fn as_literal(self) -> &'static str {
        match self {
            Self::SingleThread => "single_thread",
            Self::MixedThreads => "mixed_threads",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Inclusive one-based source-line range.
pub(crate) struct LineRange {
    /// First line in the range.
    pub(crate) start: u32,
    /// Last line in the range.
    pub(crate) end: u32,
}

impl LineRange {
    #[must_use]
    pub(crate) fn contains(self, line: u32) -> bool {
        self.start <= line && line <= self.end
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// One-based source lines used to check fixture stack frames.
pub(crate) struct SourceLineMarkers {
    /// Line containing the `rust_entry` marker.
    pub(crate) rust_entry_line: u32,
    /// Line containing the `rust_middle` marker.
    pub(crate) rust_middle_line: u32,
    /// Lines occupied by the busy Rust leaf loop.
    pub(crate) rust_leaf_line_range: LineRange,
    /// Lines occupied by the blocking native-only leaf loop.
    pub(crate) rust_native_leaf_line_range: LineRange,
}

/// Rendered Python driver and the source lines used in assertions.
pub(crate) struct RenderedRustHybridScript {
    /// Complete Python source.
    pub(crate) script: String,
    /// One-based line where Python calls into Rust.
    pub(crate) py_callback_line: u32,
    /// One-based module line for the single-thread scenario.
    ///
    /// Mixed-thread scripts return `None` because their callback runs in a
    /// worker function.
    pub(crate) module_line: Option<u32>,
}

/// Compiled Rust library, Python extension, and driver template.
///
/// The temporary build directory stays alive for the lifetime of this value.
pub(crate) struct CompiledRustHybridFixture {
    _build_dir: TempDir,
    module_dir: PathBuf,
    driver_template: String,
    library_file_name: String,
    source_markers: SourceLineMarkers,
}

impl CompiledRustHybridFixture {
    /// Compile the debug Rust library and its C Python extension.
    #[must_use]
    pub(crate) fn build() -> Self {
        let fixture_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("rust_hybrid_ctypes");
        let rust_source_path = fixture_dir.join("lib.rs");
        let module_source_path = fixture_dir.join("module.c");
        let driver_template_path = fixture_dir.join("driver.py.tmpl");

        let rust_source = std::fs::read_to_string(&rust_source_path)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", rust_source_path.display()));
        let driver_template = std::fs::read_to_string(&driver_template_path)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", driver_template_path.display()));

        let build_dir = tempfile::tempdir().expect("Failed to create Rust hybrid fixture temp dir");
        let extension_suffix = python_extension_suffix();
        let library_file_name = format!("{DLL_PREFIX}chronon_rust_hybrid_fixture{DLL_SUFFIX}");
        let library_path = build_dir.path().join(&library_file_name);
        let module_path = build_dir
            .path()
            .join(format!("chronon_rust_hybrid_fixture{extension_suffix}"));
        let module_dir = build_dir.path().to_path_buf();

        compile_rust_fixture(&rust_source_path, &library_path);
        compile_python_extension_module(&module_source_path, &library_path, &module_path);

        Self {
            _build_dir: build_dir,
            module_dir,
            driver_template,
            library_file_name,
            source_markers: SourceLineMarkers {
                rust_entry_line: marker_line(&rust_source, MARKER_RUST_ENTRY),
                rust_middle_line: marker_line(&rust_source, MARKER_RUST_MIDDLE),
                rust_leaf_line_range: LineRange {
                    start: marker_line(&rust_source, MARKER_RUST_LEAF_LOOP_START),
                    end: marker_line(&rust_source, MARKER_RUST_LEAF_LOOP_END),
                },
                rust_native_leaf_line_range: LineRange {
                    start: marker_line(&rust_source, MARKER_RUST_NATIVE_LEAF_LOOP_START),
                    end: marker_line(&rust_source, MARKER_RUST_NATIVE_LEAF_LOOP_END),
                },
            },
        }
    }

    #[must_use]
    /// Substitute the module directory, port, and scenario in the driver.
    ///
    /// The returned line numbers refer to the rendered script.
    pub(crate) fn render_script(
        &self,
        port: u16,
        scenario: RustHybridScenario,
    ) -> RenderedRustHybridScript {
        let module_dir_literal = format!("{:?}", self.module_dir.to_string_lossy());
        let script = self
            .driver_template
            .replace("__MODULE_DIR_LITERAL__", &module_dir_literal)
            .replace("__PORT__", &port.to_string())
            .replace("__SCENARIO_LITERAL__", scenario.as_literal());

        RenderedRustHybridScript {
            py_callback_line: marker_line(&script, MARKER_PY_CALLBACK),
            module_line: match scenario {
                RustHybridScenario::SingleThread => {
                    Some(marker_line(&script, MARKER_SINGLE_THREAD_MODULE))
                }
                RustHybridScenario::MixedThreads => {
                    Some(marker_line(&script, MARKER_MIXED_THREADS_MODULE))
                }
            },
            script,
        }
    }
}

#[allow(dead_code)]
/// Running Python process backed by a compiled hybrid fixture.
pub(crate) struct PythonRustHybridFixture {
    python: PythonFixture,
    compiled: CompiledRustHybridFixture,
    py_callback_line: u32,
    module_line: Option<u32>,
}

#[allow(dead_code)]
impl PythonRustHybridFixture {
    /// Build the libraries, render the selected driver, and spawn Python.
    pub(crate) fn spawn(port: u16, scenario: RustHybridScenario) -> Self {
        let compiled = CompiledRustHybridFixture::build();
        let rendered = compiled.render_script(port, scenario);
        let python = PythonFixture::spawn_script_named(&rendered.script, "rust_hybrid_fixture.py");

        Self {
            python,
            compiled,
            py_callback_line: rendered.py_callback_line,
            module_line: rendered.module_line,
        }
    }

    pub(crate) fn pid(&self) -> i32 {
        self.python.pid()
    }

    pub(crate) fn library_file_name(&self) -> &str {
        &self.compiled.library_file_name
    }

    pub(crate) fn script_path(&self) -> &Path {
        self.python.script_path.as_path()
    }

    pub(crate) fn py_callback_line(&self) -> u32 {
        self.py_callback_line
    }

    pub(crate) fn module_line(&self) -> Option<u32> {
        self.module_line
    }

    pub(crate) fn source_markers(&self) -> SourceLineMarkers {
        self.compiled.source_markers
    }
}

/// Return the one-based line containing `marker`.
///
/// Panics when the marker is absent.
fn marker_line(text: &str, marker: &str) -> u32 {
    text.lines()
        .position(|line| line.contains(marker))
        .map(|line| (line + 1) as u32)
        .unwrap_or_else(|| panic!("Expected marker {marker} in rendered fixture"))
}

fn python_extension_suffix() -> String {
    let python = std::env::var("CHRONON_TEST_PYTHON")
        .expect("CHRONON_TEST_PYTHON must be set to build the Rust hybrid fixture");
    let output = Command::new(&python)
        .args([
            "-c",
            "import importlib.machinery; print(importlib.machinery.EXTENSION_SUFFIXES[0])",
        ])
        .output()
        .unwrap_or_else(|e| panic!("Failed to query extension suffix from {python}: {e}"));

    assert!(
        output.status.success(),
        "Failed to query Python extension suffix from {python}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    String::from_utf8(output.stdout)
        .expect("Python extension suffix was not valid UTF-8")
        .trim()
        .to_string()
}

fn python_include_dirs() -> Vec<String> {
    let python = std::env::var("CHRONON_TEST_PYTHON")
        .expect("CHRONON_TEST_PYTHON must be set to build the Rust hybrid fixture");
    let output = Command::new(&python)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_paths()['include']); print(sysconfig.get_paths().get('platinclude', ''))",
        ])
        .output()
        .unwrap_or_else(|e| panic!("Failed to query Python include dirs from {python}: {e}"));

    assert!(
        output.status.success(),
        "Failed to query Python include dirs from {python}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let mut include_dirs = Vec::new();
    for line in String::from_utf8(output.stdout)
        .expect("Python include dirs were not valid UTF-8")
        .lines()
    {
        let line = line.trim();
        if !line.is_empty() && !include_dirs.iter().any(|existing| existing == line) {
            include_dirs.push(line.to_string());
        }
    }

    assert!(
        !include_dirs.is_empty(),
        "Python include dir query for {python} returned no usable paths"
    );

    include_dirs
}

fn compile_rust_fixture(source_path: &Path, library_path: &Path) {
    let output = Command::new("rustc")
        .args([
            "--crate-type",
            "cdylib",
            "--edition",
            "2021",
            "-g",
            "-C",
            "opt-level=0",
            "-o",
            library_path.to_str().unwrap(),
            source_path.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to run rustc for Rust hybrid fixture");

    assert!(
        output.status.success(),
        "Rust hybrid fixture compilation failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn compile_python_extension_module(
    module_source_path: &Path,
    library_path: &Path,
    module_path: &Path,
) {
    let include_dirs = python_include_dirs();
    let build_dir = library_path
        .parent()
        .expect("Rust hybrid fixture library path should have a parent directory");

    let mut command = Command::new("cc");
    #[cfg(target_os = "macos")]
    command.arg("-bundle");
    #[cfg(not(target_os = "macos"))]
    command.arg("-shared");
    #[cfg(not(target_os = "macos"))]
    command.arg("-fPIC");

    for include_dir in include_dirs {
        command.arg(format!("-I{include_dir}"));
    }

    command
        .arg(module_source_path)
        .arg(library_path)
        // The extension and Rust library share the temporary build directory.
        // Embed that path so the loader can resolve the Rust library.
        .arg(format!("-Wl,-rpath,{}", build_dir.display()))
        .arg("-o")
        .arg(module_path);

    #[cfg(target_os = "macos")]
    {
        command.arg("-undefined").arg("dynamic_lookup");
    }

    let output = command
        .output()
        .expect("Failed to run C compiler for Rust hybrid Python module");

    assert!(
        output.status.success(),
        "Rust hybrid Python module compilation failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
