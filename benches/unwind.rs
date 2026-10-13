//! Stack-only costs. Collected rows include return-value destruction; stopping
//! rows stream completed capture attempts and include pending-stop waits.

use super::*;

fn has_frames(results: &[InterpreterResult]) -> bool {
    let mut found = false;
    for thread in results.iter().flat_map(|result| &result.threads) {
        if thread.incomplete_reason.is_some() {
            return false;
        }
        found |= thread
            .stack
            .iter_all()
            .any(|frame| frame.as_python().is_some());
    }
    found
}

fn has_all_threads(results: &[InterpreterResult]) -> bool {
    has_frames(results)
        && results
            .iter()
            .map(|result| result.threads.len())
            .sum::<usize>()
            == THREADS.shape.threads
        && results
            .iter()
            .flat_map(|result| &result.threads)
            .all(|thread| {
                thread
                    .stack
                    .iter_all()
                    .any(|frame| frame.as_python().is_some())
            })
}

macro_rules! measure {
    ($name:ident, $ctor:expr, $workload:expr) => {
        measure!($name, $ctor, $workload, has_frames);
    };
    ($name:ident, $ctor:expr, $workload:expr, $valid:expr) => {
        #[divan::bench(sample_size = 10, min_time = 0.2)]
        fn $name(bencher: Bencher) {
            let label = concat!(module_path!(), "::", stringify!($name));
            let mut fixture = $ctor(label, &$workload);
            drive(bencher, label, &mut fixture, |unwinder| {
                unwinder.get_stack_trace().is_ok_and(|r| $valid(&r))
            });
        }
    };
}

mod cache_requested {
    use super::*;
    measure!(shallow, python, SHALLOW);
    measure!(nested, python, NESTED);
    measure!(deep_static, python, DEEP_STATIC);
    measure!(threads, python, THREADS, has_all_threads);
}

mod uncached {
    use super::*;

    fn fixture(label: &str, workload: &Workload) -> PythonFixture {
        let mut config = unwinder_config(false, false);
        config.python.frame_cache = None;
        PythonFixture::with_config(label, workload, config, ThreadSelection::AllThreads)
    }

    measure!(shallow, fixture, SHALLOW);
    measure!(nested, fixture, NESTED);
    measure!(deep_static, fixture, DEEP_STATIC);
}

#[cfg(target_os = "linux")]
mod memory_reader {
    use super::*;
    use chronon::LinuxMemoryReader;

    #[divan::bench(
        args = [LinuxMemoryReader::ProcessVmReadv, LinuxMemoryReader::ProcMem],
        sample_size = 10,
        min_time = 0.2
    )]
    fn deep_static(bencher: Bencher, reader: LinuxMemoryReader) {
        let label = format!("unwind::memory_reader::deep_static::{reader:?}");
        let mut config = unwinder_config(false, false);
        config.python.frame_cache = None;
        config.attach = config.attach.with_memory_reader(reader);
        let mut fixture =
            PythonFixture::with_config(&label, &DEEP_STATIC, config, ThreadSelection::AllThreads);
        drive(bencher, &label, &mut fixture, |unwinder| {
            unwinder.get_stack_trace().is_ok_and(|r| has_frames(&r))
        });
    }
}

mod subinterpreters {
    use super::*;

    // The same OS thread enters two subinterpreters. The capture must preserve
    // all three Python segments and interpreter identities in the merged stack.
    const NESTED_INTERPRETERS: Workload = Workload {
        source: r#"
import threading

api = '''try:
    import _interpreters as interpreters
    execute = interpreters.exec
except ImportError:
    import _xxsubinterpreters as interpreters
    execute = interpreters.run_string
'''
exec(api)
inner = '''import time
def inner_worker():
    print("READY", flush=True)
    time.sleep(10000)
inner_worker()
'''
outer = api + f'''def outer_worker():
    inner = interpreters.create()
    execute(inner, {inner!r})
outer_worker()
'''
def main_worker():
    outer_id = interpreters.create()
    execute(outer_id, outer)
thread = threading.Thread(target=main_worker)
thread.start()
thread.join()
"#,
        shape: Shape::new(2, 6),
    };

    fn validate(results: &[InterpreterResult]) -> [i64; 3] {
        assert_eq!(results.len(), 3, "expected three interpreter groups");
        let ids = std::array::from_fn(|index| results[index].interpreter_id);
        assert!(ids.contains(&0), "missing main interpreter");
        assert!(
            ids[0] != ids[1] && ids[0] != ids[2] && ids[1] != ids[2],
            "duplicate interpreter groups: {ids:?}"
        );
        assert!(has_frames(results), "incomplete subinterpreter stacks");
        let threads: Vec<_> = results.iter().flat_map(|result| &result.threads).collect();
        assert_eq!(threads.len(), 2, "expected main and worker OS threads");
        assert_ne!(threads[0].thread_id, threads[1].thread_id);
        let merged = threads
            .iter()
            .find(|thread| {
                thread
                    .stack
                    .iter_all()
                    .any(|frame| frame.func_name() == "inner_worker")
            })
            .expect("missing innermost subinterpreter frame");
        let names: Vec<_> = merged
            .stack
            .iter_all()
            .map(|frame| frame.func_name())
            .collect();
        let positions = ["inner_worker", "outer_worker", "main_worker"].map(|name| {
            assert_eq!(names.iter().filter(|value| **value == name).count(), 1);
            names.iter().position(|value| *value == name).unwrap()
        });
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        ids
    }

    #[divan::bench(sample_size = 10, min_time = 0.2)]
    fn nested(bencher: Bencher) {
        let label = "unwind::subinterpreters::nested";
        let mut config = unwinder_config(false, false);
        config.python.subinterpreters = true;
        let mut fixture = PythonFixture::with_config(
            label,
            &NESTED_INTERPRETERS,
            config,
            ThreadSelection::AllThreads,
        );
        let ids = validate(
            &fixture
                .unwinder
                .get_stack_trace()
                .expect("read interpreter groups"),
        );
        drive(bencher, label, &mut fixture, |unwinder| {
            unwinder.get_stack_trace().is_ok_and(|results| {
                has_frames(&results)
                    && results.len() == ids.len()
                    && ids
                        .iter()
                        .all(|id| results.iter().any(|result| result.interpreter_id == *id))
            })
        });
        assert_eq!(
            validate(
                &fixture
                    .unwinder
                    .get_stack_trace()
                    .expect("validate interpreter groups")
            ),
            ids
        );
    }
}

mod blocking {
    use super::*;
    macro_rules! measure_blocking {
        ($name:ident, $workload:ident) => {
            #[divan::bench(sample_size = 10, min_time = 0.2)]
            fn $name(bencher: Bencher) {
                let label = concat!(module_path!(), "::", stringify!($name));
                let mut fixture = super::super::blocking(label, &$workload);
                bencher
                    .counter(divan::counter::ItemsCount::new(1u32))
                    .bench_local(|| {
                        complete_attempt(label, &mut fixture.health, false, || {
                            let mut pass = capture_pass(&mut fixture.unwinder);
                            pass.require_threads($workload.shape.threads);
                            pass
                        });
                    });
                fixture.health.assert_healthy(label);
            }
        };
    }

    measure_blocking!(shallow, SHALLOW);
    measure_blocking!(deep_static, DEEP_STATIC);
    measure_blocking!(threads, THREADS);

    // Static sleeping threads exercise the sleeping-stack reuse path.
    const IDLE: Workload = Workload {
        source: r"
import threading
import time
barrier = threading.Barrier(9)
def sleep_nested(depth, announce=False):
    if depth:
        return sleep_nested(depth - 1, announce)
    barrier.wait()
    if announce:
        print('READY', flush=True)
    time.sleep(10000)
for _ in range(8):
    threading.Thread(target=sleep_nested, args=(32,), daemon=True).start()
sleep_nested(32, True)
",
        shape: Shape::new(9, 9 * 30),
    };

    fn sample_sleeping(unwinder: &mut InitializedPythonUnwinder) -> CapturePass {
        let mut pass = CapturePass::default();
        pass.error = unwinder
            .for_each_thread_sample(|sample| {
                if pass.observe(&sample) {
                    pass.incomplete |= sample.frames.len() < 30;
                }
                Ok(())
            })
            .err();
        pass.require_threads(IDLE.shape.threads);
        pass
    }

    #[divan::bench(sample_size = 10, min_time = 0.2)]
    fn sleeping_threads(bencher: Bencher) {
        let label = "unwind::blocking::sleeping_threads";
        let mut fixture = super::super::blocking(label, &IDLE);
        // get_stack_trace requests optional locals and prevents saved sleeping
        // stack reuse. The streaming API matches the CLI sampling loop.
        let mut warmup = Health::default();
        for _ in 0..WARMUP_SAMPLES {
            let pass = complete_attempt(label, &mut warmup, false, || {
                sample_sleeping(&mut fixture.unwinder)
            });
            assert!(
                pass.is_useful(false),
                "{label}: incomplete warmup: {pass:?}"
            );
        }
        bencher
            .counter(divan::counter::ItemsCount::new(1u32))
            .bench_local(|| {
                complete_attempt(label, &mut fixture.health, false, || {
                    sample_sleeping(&mut fixture.unwinder)
                });
            });
        fixture.health.assert_healthy(label);
        let pass = complete_attempt(label, &mut warmup, false, || {
            sample_sleeping(&mut fixture.unwinder)
        });
        assert!(
            pass.is_useful(false),
            "{label}: incomplete final capture: {pass:?}"
        );
    }
}

mod native {
    use super::*;

    #[derive(Debug, Default)]
    struct Rejections {
        capture_errors: u64,
        incomplete: u64,
        pending: u64,
        missing_python: u64,
        missing_native: u64,
        last_error: Option<chronon::Error>,
    }

    impl Rejections {
        fn record(&mut self, pass: CapturePass) {
            if pass.is_useful(true) {
                return;
            }
            match pass.error {
                Some(error) => {
                    self.capture_errors += 1;
                    self.last_error = Some(error);
                }
                None if pass.incomplete => self.incomplete += 1,
                None if pass.pending > 0 => self.pending += 1,
                None if pass.missing_python || pass.shape.frames == 0 => self.missing_python += 1,
                None => self.missing_native += 1,
            }
        }
    }

    fn run(
        bencher: Bencher,
        label: &str,
        workload: &Workload,
        symbols: chronon::NativeSymbolizationMode,
    ) {
        let mut fixture = HybridFixture::with_symbols(label, workload, symbols);
        let mut rejected = Rejections::default();
        // One timed operation completes one capture attempt, including any
        // pending-stop waits. A flood of cheap pending polls cannot improve the
        // reported capture rate. Successful attempts require both frame kinds.
        bencher
            .counter(divan::counter::ItemsCount::new(1u32))
            .bench_local(|| {
                let pass = complete_attempt(label, &mut fixture.health, true, || {
                    let mut pass = capture_pass(&mut fixture.unwinder);
                    pass.require_threads(workload.shape.threads);
                    pass
                });
                rejected.record(pass);
            });
        fixture
            .health
            .assert_healthy_with_details(label, format_args!("{rejected:?}"));
    }

    macro_rules! native_bench {
        ($name:ident, $workload:ident, $symbols:ident) => {
            #[divan::bench(sample_size = 10, min_time = 0.2)]
            fn $name(bencher: Bencher) {
                run(
                    bencher,
                    concat!(module_path!(), "::", stringify!($name)),
                    &$workload,
                    chronon::NativeSymbolizationMode::$symbols,
                );
            }
        };
    }

    native_bench!(parked_full, NATIVE_NESTED, Full);
    native_bench!(parked_functions, NATIVE_NESTED, Functions);
    native_bench!(parked_dynsym, NATIVE_NESTED, Dynsym);
    native_bench!(threads_full, THREADS, Full);
}

mod options {
    use super::*;

    fn has_opcodes(results: &[InterpreterResult]) -> bool {
        has_frames(results)
            && results
                .iter()
                .flat_map(|result| &result.threads)
                .flat_map(|thread| thread.stack.iter_all())
                .any(|frame| {
                    frame
                        .as_python()
                        .is_some_and(|frame| frame.opcode.is_some())
                })
    }

    fn has_one_thread(results: &[InterpreterResult]) -> bool {
        has_frames(results)
            && results
                .iter()
                .map(|result| result.threads.len())
                .sum::<usize>()
                == 1
    }

    fn opcodes(label: &str, workload: &Workload) -> PythonFixture {
        let mut config = unwinder_config(false, false);
        config.python.opcodes = true;
        PythonFixture::with_config(label, workload, config, ThreadSelection::AllThreads)
    }

    fn status(label: &str, workload: &Workload) -> PythonFixture {
        let mut config = unwinder_config(false, false);
        // All retains every thread but also reads scheduler state, unlike Wall.
        config.profiling.set_mode(chronon::ProfilingMode::All);
        PythonFixture::with_config(label, workload, config, ThreadSelection::AllThreads)
    }

    fn main_thread(label: &str, workload: &Workload) -> PythonFixture {
        let one_thread = Workload {
            source: workload.source,
            shape: Shape::new(1, 1),
        };
        PythonFixture::with_config(
            label,
            &one_thread,
            unwinder_config(false, false),
            ThreadSelection::MainThread,
        )
    }

    measure!(nested_opcodes, opcodes, NESTED, has_opcodes);
    measure!(threads_scheduler_status, status, THREADS, has_all_threads);
    measure!(threads_main_only, main_thread, THREADS, has_one_thread);
}

mod startup {
    use super::*;

    fn run(
        bencher: Bencher,
        label: &str,
        shape: Shape,
        mut sample: impl FnMut() -> chronon::Result<Vec<InterpreterResult>>,
    ) {
        let first = sample().unwrap_or_else(|error| panic!("{label}: {error}"));
        shape.check(label, Shape::of(&first));
        assert!(has_frames(&first), "{label}: incomplete first stack");
        drop(first);

        let mut health = Health::default();
        bencher
            .counter(divan::counter::ItemsCount::new(1u32))
            .bench_local(|| health.record(sample().is_ok_and(|stack| has_frames(&stack))));
        health.assert_healthy(label);
    }

    #[divan::bench(sample_size = 1)]
    fn python_attach_first_stack(bencher: Bencher) {
        let target = Target::spawn(DEEP_STATIC.source);
        run(bencher, "first Python sample", DEEP_STATIC.shape, || {
            let mut unwinder =
                PythonUnwinder::with_config(target.pid, unwinder_config(false, false))
                    .expect("attach Python")
                    .init(ThreadSelection::AllThreads)
                    .expect("initialize Python");
            unwinder.get_stack_trace()
        });
    }

    #[divan::bench(sample_size = 1)]
    fn native_attach_first_stack(bencher: Bencher) {
        let target = Target::spawn(DEEP_STATIC.source);
        let label = "first hybrid sample";
        let sample = |health: &mut Health| {
            let mut unwinder =
                HybridUnwinder::attach_with_config(target.pid, unwinder_config(false, true))
                    .expect("attach hybrid")
                    .init(ThreadSelection::AllThreads)
                    .expect("initialize hybrid");
            complete_attempt(label, health, true, || capture_pass(&mut unwinder))
        };
        // Complete one attachment before measuring so READY cannot race the
        // first stop. Every timed operation still attaches and detaches anew.
        let first = sample(&mut Health::default());
        DEEP_STATIC.shape.with_native().check(label, first.shape);
        assert!(
            first.is_useful(true),
            "{label}: incomplete first stack: {first:?}"
        );
        let mut health = Health::default();
        bencher
            .counter(divan::counter::ItemsCount::new(1u32))
            .bench_local(|| {
                sample(&mut health);
            });
        health.assert_healthy(label);
    }
}
