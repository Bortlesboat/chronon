//! Live locals extraction and direct one-shot dump costs.

use chronon::{LocalRenderMode, ProfilingMode, PythonUnwinder, ThreadSelection, UnwinderConfig};
use chronon_python_engine::objects::locals::{FrameVariables, Variable};
use chronon_python_engine::preview::{
    CapturedValue, ChildItem, MissingData, SimpleValue, StopReason, ValueEntry, ValueIndex,
    ValueStatus,
};
use chronon_python_engine::ValueKind;
use chronon_unwind::DumpInterpreterResult;
use divan::Bencher;

use super::{unwinder_config, Health, Target};

const SCALARS: &str = r#"
import time
module_value = {"tag": "module", "values": [1, 2, 3]}

def bench_locals(argument):
    integer = 42
    real = 3.141592653589793
    boolean = True
    nothing = None
    text = "snowman: \u2603; quotes: '\"; newline: \n"
    octets = b"\x00\x01hello\xff"
    print("READY", flush=True)
    time.sleep(10000)

bench_locals(123)
"#;

const CONTAINERS: &str = r#"
import time
module_value = {"tag": "module", "values": [1, 2, 3]}

class Record:
    def __init__(self):
        self.name = "record"
        self.values = [1, 2, 3]

class Slots:
    __slots__ = ("name", "values")
    def __init__(self):
        self.name = "slotted"
        self.values = (4, 5, 6)

def bench_locals(argument):
    sequence = [1, "two", [3, 4], None]
    mapping = {"name": "container", "items": [1, 2, 3], "active": True}
    unique = {1, 2, 3, 4}
    record = Record()
    slotted = Slots()
    print("READY", flush=True)
    time.sleep(10000)

bench_locals(123)
"#;

const SHARING_AND_CYCLES: &str = r#"
import time
module_value = {"tag": "module", "values": [1, 2, 3]}

def bench_locals(argument):
    shared = {"name": "shared", "values": [1, 2, 3]}
    aliases = [shared, shared, shared, shared]
    cycle = []
    cycle.append(cycle)
    mapping_cycle = {"shared": shared}
    mapping_cycle["self"] = mapping_cycle
    print("READY", flush=True)
    time.sleep(10000)

bench_locals(123)
"#;

// Distinct instances exercise graph bookkeeping and repeated type/descriptor
// metadata reads. The budget fixture below intentionally shares one integer.
const DISTINCT_OBJECTS: &str = r#"
import time
module_value = {"tag": "module", "values": [1, 2, 3]}

class Record:
    def __init__(self, index):
        self.index = index
        self.label = f"record-{index}"

class Slots:
    __slots__ = ("index", "label")
    def __init__(self, index):
        self.index = index
        self.label = f"slots-{index}"

def bench_locals(argument):
    records = [Record(1000 + index) for index in range(256)]
    slots = [Slots(2000 + index) for index in range(256)]
    print("READY", flush=True)
    time.sleep(10000)

bench_locals(123)
"#;

// Both modes must stop at their container limits. Repeated integers keep the
// target small while still requiring the verbose reader to visit 16K edges.
const BUDGET_LIMITS: &str = r#"
import time
module_value = {"tag": "module", "values": [1, 2, 3]}

def bench_locals(argument):
    wide = [42] * 32768
    long_text = "\u2603\n" * 4096
    deep = [0]
    for _ in range(20):
        deep = [deep]
    print("READY", flush=True)
    time.sleep(10000)

bench_locals(123)
"#;

const DEEP_FRAMES: &str = r#"
import time
module_value = {"tag": "module", "values": [1, 2, 3]}

class Slots:
    __slots__ = ("index", "label")
    def __init__(self, index):
        self.index = index
        self.label = f"depth-{index}"

def make_workload():
    captured = ("closure", 456)
    def bench_locals(argument, depth):
        closure_value = captured
        slotted = Slots(depth)
        if depth:
            return bench_locals(argument, depth - 1)
        print("READY", flush=True)
        time.sleep(10000)
    return bench_locals

make_workload()(123, 32)
"#;

#[derive(Clone, Copy, Debug)]
enum Fixture {
    Scalars,
    Containers,
    SharingAndCycles,
    DistinctObjects,
    BudgetLimits,
    DeepFrames,
}

impl Fixture {
    fn source(self) -> &'static str {
        match self {
            Self::Scalars => SCALARS,
            Self::Containers => CONTAINERS,
            Self::SharingAndCycles => SHARING_AND_CYCLES,
            Self::DistinctObjects => DISTINCT_OBJECTS,
            Self::BudgetLimits => BUDGET_LIMITS,
            Self::DeepFrames => DEEP_FRAMES,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    Disabled,
    Normal,
    Verbose,
}

impl Mode {
    fn render_mode(self) -> Option<LocalRenderMode> {
        match self {
            Self::Disabled => None,
            Self::Normal => Some(LocalRenderMode::Normal),
            Self::Verbose => Some(LocalRenderMode::Verbose),
        }
    }
}

fn config(mode: Mode) -> UnwinderConfig {
    let mut config = unwinder_config(false, false);
    config.python.locals = mode.render_mode();
    config.python.subinterpreters = true;
    config.profiling.set_mode(ProfilingMode::All);
    config
}

fn fixture_locals(results: &[DumpInterpreterResult]) -> Option<&FrameVariables> {
    fixture_frame_locals(results).next()
}

fn fixture_frame_locals(
    results: &[DumpInterpreterResult],
) -> impl Iterator<Item = &FrameVariables> {
    results
        .iter()
        .flat_map(|interpreter| &interpreter.threads)
        .flat_map(|thread| {
            thread
                .thread_info
                .stack
                .iter_all()
                .filter_map(|frame| frame.as_python())
                .filter(|frame| !frame.is_synthetic())
                .zip(thread.thread_info.python_frame_locals.iter().flatten())
                .filter_map(|(frame, bindings)| {
                    (frame.func_name.rsplit('.').next() == Some("bench_locals")).then_some(bindings)
                })
        })
}

fn has_complete_capture(results: &[DumpInterpreterResult], mode: Mode) -> bool {
    let mut has_frames = false;
    for thread in results.iter().flat_map(|interpreter| &interpreter.threads) {
        if thread.thread_info.incomplete_reason.is_some() {
            return false;
        }
        if mode.render_mode().is_some()
            && !thread
                .thread_info
                .python_frame_locals
                .as_ref()
                .is_some_and(|frames| {
                    !frames.is_empty() && frames.iter().all(|locals| !locals.variables().is_empty())
                })
        {
            return false;
        }
        has_frames |= !thread.thread_info.stack.is_empty();
    }
    has_frames
}

fn usable(results: &[DumpInterpreterResult], mode: Mode) -> bool {
    if !has_complete_capture(results, mode) {
        return false;
    }
    if mode.render_mode().is_some() {
        return fixture_locals(results).is_some_and(|locals| !locals.variables().is_empty());
    }
    results
        .iter()
        .flat_map(|interpreter| &interpreter.threads)
        .any(|thread| {
            thread.thread_info.stack.iter_all().any(|frame| {
                frame
                    .as_python()
                    .is_some_and(|frame| frame.func_name.rsplit('.').next() == Some("bench_locals"))
            })
        })
}

fn binding<'a>(locals: &'a FrameVariables, name: &str) -> &'a Variable {
    locals
        .variables()
        .iter()
        .find(|binding| binding.name().value.equals_str(name))
        .unwrap_or_else(|| panic!("fixture did not capture local {name}"))
}

fn entry(preview: &CapturedValue, id: ValueIndex) -> &ValueEntry {
    preview.entry(id).expect("fixture arena contains the node")
}

fn root(preview: &CapturedValue) -> &ValueEntry {
    entry(preview, preview.root())
}

fn contains_recursion(preview: &CapturedValue, id: ValueIndex) -> bool {
    match entry(preview, id) {
        ValueEntry::Simple(SimpleValue::Status(ValueStatus::Recursion)) => true,
        ValueEntry::Children { items, .. } => items.iter().any(|edge| match edge {
            ChildItem::Value(value) | ChildItem::Attr { value, .. } => {
                contains_recursion(preview, *value)
            }
            ChildItem::KeyValue { key, value } => {
                contains_recursion(preview, *key) || contains_recursion(preview, *value)
            }
        }),
        _ => false,
    }
}

fn validate(results: &[DumpInterpreterResult], mode: Mode, fixture: Fixture) {
    assert!(usable(results, mode), "fixture frame or locals are missing");
    if mode.render_mode().is_none() {
        assert!(results
            .iter()
            .flat_map(|interpreter| &interpreter.threads)
            .all(|thread| thread.thread_info.python_frame_locals.is_none()));
        return;
    }
    let locals = fixture_locals(results).expect("checked fixture locals");
    let globals = results
        .iter()
        .flat_map(|interpreter| &interpreter.threads)
        .filter_map(|thread| thread.thread_info.python_frame_locals.as_ref())
        .flatten()
        .find(|locals| locals.is_globals_namespace())
        .expect("module globals are missing");
    assert!(matches!(
        root(binding(globals, "module_value").value()),
        ValueEntry::Children {
            kind: ValueKind::Dict,
            ..
        }
    ));
    let argument = binding(locals, "argument");
    assert!(argument.is_argument(), "argument metadata is missing");
    assert!(matches!(
        root(argument.value()),
        ValueEntry::Simple(SimpleValue::Int(123))
    ));
    match fixture {
        Fixture::Scalars => validate_scalars(locals),
        Fixture::Containers => validate_containers(locals),
        Fixture::SharingAndCycles => validate_sharing_and_cycles(locals),
        Fixture::DistinctObjects => validate_distinct_objects(locals, mode),
        Fixture::BudgetLimits => validate_budget_limits(locals, mode),
        Fixture::DeepFrames => validate_deep_frames(results),
    }
}

fn validate_scalars(locals: &FrameVariables) {
    assert!(matches!(
        root(binding(locals, "integer").value()),
        ValueEntry::Simple(SimpleValue::Int(42))
    ));
    assert!(matches!(
        root(binding(locals, "text").value()),
        ValueEntry::Simple(SimpleValue::Str(text))
            if text.value.codepoints().contains(&u32::from('☃'))
    ));
    assert!(matches!(
        root(binding(locals, "octets").value()),
        ValueEntry::Simple(SimpleValue::Bytes(_))
    ));
}

fn validate_containers(locals: &FrameVariables) {
    for (name, expected) in [
        ("sequence", ValueKind::List),
        ("mapping", ValueKind::Dict),
        ("unique", ValueKind::Set),
        ("record", ValueKind::Generic),
        ("slotted", ValueKind::Generic),
    ] {
        assert!(matches!(
            root(binding(locals, name).value()),
            ValueEntry::Children { kind, items, .. } if *kind == expected && !items.is_empty()
        ));
    }
}

fn validate_sharing_and_cycles(locals: &FrameVariables) {
    for name in ["cycle", "mapping_cycle"] {
        let preview = binding(locals, name).value();
        assert!(contains_recursion(preview, preview.root()));
    }
    assert!(matches!(
        root(binding(locals, "aliases").value()),
        ValueEntry::Children { items, .. } if items.len() == 4
    ));
}

fn validate_object_fields(preview: &CapturedValue, id: ValueIndex, index: usize, label: &str) {
    let ValueEntry::Children {
        kind: ValueKind::Generic,
        items,
        ..
    } = entry(preview, id)
    else {
        panic!("object attributes are missing");
    };
    for name in ["index", "label"] {
        let value = items
            .iter()
            .find_map(|edge| match edge {
                ChildItem::Attr { label, value } if label.value.equals_str(name) => Some(*value),
                _ => None,
            })
            .unwrap_or_else(|| panic!("object attribute {name} is missing"));
        match entry(preview, value) {
            ValueEntry::Simple(SimpleValue::Int(value)) if name == "index" => {
                assert_eq!(
                    *value,
                    i64::try_from(index).expect("fixture index fits i64")
                );
            }
            ValueEntry::Simple(SimpleValue::Str(text)) if name == "label" => {
                assert!(text.value.equals_str(label));
                assert_eq!(text.omitted, MissingData::None);
            }
            _ => panic!("object attribute {name} has an unreadable value"),
        }
    }
}

fn validate_distinct_objects(locals: &FrameVariables, mode: Mode) {
    let count = match mode {
        Mode::Normal => 16,
        Mode::Verbose => 256,
        Mode::Disabled => unreachable!("disabled mode has no locals"),
    };
    for (name, start, prefix) in [("records", 1000, "record"), ("slots", 2000, "slots")] {
        let preview = binding(locals, name).value();
        let ValueEntry::Children {
            kind: ValueKind::List,
            items,
            omitted,
            ..
        } = root(preview)
        else {
            panic!("distinct {name} are missing");
        };
        assert_eq!(items.len(), count);
        assert_eq!(
            *omitted,
            if count == 256 {
                MissingData::None
            } else {
                MissingData::Count(256 - count)
            }
        );
        for (index, edge) in items.iter().enumerate() {
            let ChildItem::Value(value) = edge else {
                panic!("distinct {name} is not a sequence");
            };
            let index = start + index;
            validate_object_fields(preview, *value, index, &format!("{prefix}-{index}"));
        }
    }
}

fn validate_budget_limits(locals: &FrameVariables, mode: Mode) {
    // Match the public modes' limits. These assertions prevent a faster row
    // from passing because it silently reads less than its intended workload.
    let (item_limit, text_limit) = match mode {
        Mode::Normal => (16, 256),
        Mode::Verbose => (16_384, 8192),
        Mode::Disabled => unreachable!("disabled mode has no locals"),
    };
    assert!(matches!(
        root(binding(locals, "wide").value()),
        ValueEntry::Children { items, omitted, .. }
            if items.len() == item_limit && *omitted == MissingData::Count(32768 - item_limit)
    ));
    let ValueEntry::Simple(SimpleValue::Str(text)) = root(binding(locals, "long_text").value())
    else {
        panic!("long text preview is missing");
    };
    assert!(text.value.equals_str(&"☃\n".repeat(text_limit / 2)));
    assert_eq!(
        text.omitted,
        match mode {
            Mode::Normal => MissingData::Count(8192 - text_limit),
            Mode::Verbose => MissingData::None,
            Mode::Disabled => unreachable!(),
        },
    );

    // Both modes stop after three edges. The final list remains a composite,
    // with depth-limited coverage because its children were not observed.
    let preview = binding(locals, "deep").value();
    let mut deep = preview.root();
    for depth in 0..=3 {
        let ValueEntry::Children {
            kind,
            items,
            omitted,
            ..
        } = entry(preview, deep)
        else {
            panic!("deep list is missing at depth {depth}");
        };
        assert_eq!(*kind, ValueKind::List);
        if depth == 3 {
            assert!(items.is_empty(), "depth limit was not applied");
            assert_eq!(*omitted, MissingData::Unverified(StopReason::DepthLimit));
        } else {
            assert_eq!(*omitted, MissingData::None);
            let [ChildItem::Value(child)] = items.as_slice() else {
                panic!("deep list is incomplete at depth {depth}");
            };
            deep = *child;
        }
    }
}

fn validate_deep_frames(results: &[DumpInterpreterResult]) {
    let captured_frames = fixture_frame_locals(results)
        .inspect(|locals| {
            // An initialized free-variable cell and its fast-local copy both
            // expose the captured tuple.
            for name in ["captured", "closure_value"] {
                let preview = binding(locals, name).value();
                let ValueEntry::Children {
                    kind: ValueKind::Tuple,
                    items,
                    omitted: MissingData::None,
                    ..
                } = root(preview)
                else {
                    panic!("closure tuple {name} is missing or incomplete");
                };
                let [ChildItem::Value(label), ChildItem::Value(integer)] = items.as_slice() else {
                    panic!("closure tuple {name} has the wrong shape");
                };
                assert!(matches!(
                    entry(preview, *label),
                    ValueEntry::Simple(SimpleValue::Str(label))
                        if label.omitted == MissingData::None && label.value.equals_str("closure")
                ));
                assert!(matches!(
                    entry(preview, *integer),
                    ValueEntry::Simple(SimpleValue::Int(456))
                ));
            }
            assert!(binding(locals, "argument").is_argument());
            let ValueEntry::Simple(SimpleValue::Int(depth)) =
                root(binding(locals, "depth").value())
            else {
                panic!("frame depth is unreadable");
            };
            let depth = usize::try_from(*depth).expect("frame depth is nonnegative");
            let slotted = binding(locals, "slotted").value();
            validate_object_fields(slotted, slotted.root(), depth, &format!("depth-{depth}"));
        })
        .count();
    assert_eq!(captured_frames, 33, "closure slots are missing from frames");
}

/// Reuse one attachment and time stack walking, locals reads, graph expansion,
/// preview allocation, and destruction. Process startup and validation are out
/// of the timed region. Disabled rows are the matching stack-only baseline.
mod capture {
    use super::*;

    fn run(bencher: Bencher, mode: Mode, fixture: Fixture, label: &str) {
        let target = Target::spawn(fixture.source());
        let mut unwinder = PythonUnwinder::with_config(target.pid, config(mode))
            .and_then(|unwinder| unwinder.init(ThreadSelection::AllThreads))
            .expect("attach locals fixture");
        let results = unwinder
            .get_dump_stack_trace()
            .expect("read fixture locals");
        validate(&results, mode, fixture);
        drop(results);
        for _ in 0..16 {
            let results = unwinder.get_dump_stack_trace().expect("warm locals reader");
            assert!(usable(&results, mode));
        }
        let mut health = Health::default();
        bencher
            .counter(divan::counter::ItemsCount::new(1u32))
            .bench_local(|| {
                let result = unwinder.get_dump_stack_trace();
                health.record(
                    result
                        .as_ref()
                        .is_ok_and(|results| has_complete_capture(results, mode)),
                );
                drop(divan::black_box(result));
            });
        health.assert_healthy(label);
        validate(
            &unwinder
                .get_dump_stack_trace()
                .expect("validate final locals"),
            mode,
            fixture,
        );
    }

    macro_rules! capture_bench {
        ($name:ident, $fixture:ident) => {
            #[divan::bench(args = [Mode::Disabled, Mode::Normal, Mode::Verbose], min_time = 0.2, sample_size = 10)]
            fn $name(bencher: Bencher, mode: Mode) {
                let label = format!("locals::capture::{}::{mode:?}", stringify!($name));
                run(bencher, mode, Fixture::$fixture, &label);
            }
        };
    }

    capture_bench!(scalars, Scalars);
    capture_bench!(containers_and_objects, Containers);
    capture_bench!(sharing_and_cycles, SharingAndCycles);
    capture_bench!(distinct_objects, DistinctObjects);
    capture_bench!(budget_limits, BudgetLimits);
    capture_bench!(deep_frames_and_closures, DeepFrames);
}

/// A fresh production dump per operation: probe, attach, capture with retries,
/// and detach. The target starts before timing; terminal presentation is excluded.
mod dump {
    use super::*;
    use chronon::capture::dump::{dump_live_process, DumpStacks, NativeDumpCollector};
    use chronon::capture::unwinder::InitUnwinder;
    use chronon::capture::StackMode;

    struct PythonFixture;

    impl NativeDumpCollector for PythonFixture {
        type Output = Vec<DumpInterpreterResult>;

        fn collect<U: InitUnwinder>(&mut self, _: &mut U) -> chronon::Result<Self::Output> {
            unreachable!("Python fixture must not fall back to native-only capture")
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Options {
        Python,
        Opcodes,
        Native,
        #[cfg(target_os = "linux")]
        Syscalls,
    }

    fn run(bencher: Bencher, mode: Mode, fixture: Fixture, options: Options) {
        let target = Target::spawn(fixture.source());
        let mut config = config(mode);
        config.python.opcodes = matches!(options, Options::Opcodes);
        config.native.enabled = matches!(options, Options::Native);
        let stack_mode = if config.native.enabled {
            StackMode::Hybrid
        } else {
            StackMode::Python
        };
        #[cfg(target_os = "linux")]
        let syscalls = matches!(options, Options::Syscalls);
        #[cfg(not(target_os = "linux"))]
        let syscalls = false;
        let collect = || {
            dump_live_process(
                target.pid,
                stack_mode,
                config,
                syscalls,
                &mut PythonFixture,
                &mut |_| {},
                &mut |_| {},
            )
        };
        #[cfg(target_os = "linux")]
        if syscalls {
            let deadline = std::time::Instant::now() + crate::READY_TIMEOUT;
            loop {
                let dump = collect().expect("wait for sleeping syscall fixture");
                let sleeping = dump.report.syscalls.as_ref().is_some_and(|syscalls| {
                    syscalls
                        .values()
                        .any(|description| description.contains("nanosleep"))
                });
                // A dump can keep the thread stopped. Detach before giving the
                // fixture a chance to advance from READY into its sleep.
                drop(dump);
                if sleeping {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "syscall fixture did not enter nanosleep before the readiness deadline",
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        let check = |phase: &str| {
            let dump =
                collect().unwrap_or_else(|error| panic!("collect {phase} live dump: {error}"));
            let DumpStacks::Python { interpreters, .. } = &dump.report.stacks else {
                panic!("Python fixture returned a native-only dump");
            };
            assert!(dump.report.complete, "{phase} dump was incomplete");
            validate(interpreters, mode, fixture);
            let mut frames = interpreters
                .iter()
                .flat_map(|interpreter| &interpreter.threads)
                .flat_map(|thread| thread.thread_info.stack.iter_all());
            match options {
                Options::Opcodes => assert!(
                    frames.any(|frame| frame
                        .as_python()
                        .is_some_and(|frame| frame.opcode.is_some())),
                    "dump omitted opcodes",
                ),
                Options::Native => assert!(
                    frames.any(|frame| frame.is_native() && frame.func_name() != "<unknown>"),
                    "dump omitted resolved native frames",
                ),
                #[cfg(target_os = "linux")]
                Options::Syscalls => assert!(
                    dump.report.syscalls.as_ref().is_some_and(|syscalls| {
                        syscalls
                            .values()
                            .any(|description| description.contains("nanosleep"))
                    }),
                    "dump omitted the sleeping thread's syscall",
                ),
                Options::Python => {}
            }
        };
        check("initial");
        let mut health = Health::default();
        bencher
            .counter(divan::counter::ItemsCount::new(1u32))
            .bench_local(|| {
                let result = collect();
                health.record(result.as_ref().is_ok_and(|dump| {
                    dump.report.complete
                        && matches!(&dump.report.stacks, DumpStacks::Python { interpreters, .. }
                        if has_complete_capture(interpreters, mode))
                }));
                // Dropping the complete result also detaches its live unwinder.
                drop(divan::black_box(result));
            });
        health.assert_healthy(&format!("locals::dump::{fixture:?}::{mode:?}::{options:?}"));
        check("final");
    }

    #[divan::bench(
        args = [Mode::Disabled, Mode::Normal, Mode::Verbose],
        sample_size = 1
    )]
    fn attach_capture_detach(bencher: Bencher, mode: Mode) {
        run(bencher, mode, Fixture::Containers, Options::Python);
    }

    #[divan::bench(args = [Mode::Normal, Mode::Verbose], sample_size = 1)]
    fn budget_limits(bencher: Bencher, mode: Mode) {
        run(bencher, mode, Fixture::BudgetLimits, Options::Python);
    }

    #[divan::bench(args = [Options::Opcodes, Options::Native], sample_size = 1)]
    fn with_locals(bencher: Bencher, options: Options) {
        run(bencher, Mode::Normal, Fixture::Containers, options);
    }

    #[cfg(target_os = "linux")]
    #[divan::bench(sample_size = 1)]
    fn syscalls_and_locals(bencher: Bencher) {
        run(
            bencher,
            Mode::Normal,
            Fixture::Containers,
            Options::Syscalls,
        );
    }
}
