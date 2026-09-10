//! Collector that forwards samples to multiple output collectors.

use std::io;

use chronon_process::FrameList;
use chronon_process::ThreadStatus;

use super::{Collector, OpcodeLabels, SampleRun};

/// A collector that fans every sample out to several child collectors.
pub struct MultiplexCollector {
    collectors: Vec<Box<dyn Collector>>,
}

impl MultiplexCollector {
    /// Create a collector that forwards to `collectors` in order.
    ///
    /// # Panics
    ///
    /// Panics if `collectors` is empty.
    #[must_use]
    pub fn new(collectors: Vec<Box<dyn Collector>>) -> Self {
        assert!(
            !collectors.is_empty(),
            "a multiplex collector needs at least one child"
        );
        Self { collectors }
    }

    fn record_first_error(first: &mut Option<io::Error>, result: io::Result<()>) {
        if first.is_none() {
            *first = result.err();
        }
    }
}

impl Collector for MultiplexCollector {
    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: ThreadStatus,
    ) -> io::Result<()> {
        let mut first_error = None;
        for collector in &mut self.collectors {
            Self::record_first_error(
                &mut first_error,
                collector.collect(process_id, thread_id, timestamp_us, frame_list, status),
            );
        }
        first_error.map_or(Ok(()), Err)
    }

    fn collect_run(
        &mut self,
        process_id: i32,
        thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> io::Result<()> {
        let mut first_error = None;
        for collector in &mut self.collectors {
            Self::record_first_error(
                &mut first_error,
                collector.collect_run(process_id, thread_id, run, frame_list),
            );
        }
        first_error.map_or(Ok(()), Err)
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        let mut first_error = None;
        for collector in &mut self.collectors {
            if collector.supports_snapshot() {
                Self::record_first_error(&mut first_error, collector.snapshot(output));
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn supports_snapshot(&self) -> bool {
        self.collectors
            .iter()
            .any(|collector| collector.supports_snapshot())
    }

    fn finish(self: Box<Self>) -> io::Result<()> {
        let mut first_error = None;
        for collector in self.collectors {
            Self::record_first_error(&mut first_error, collector.finish());
        }
        first_error.map_or(Ok(()), Err)
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        for collector in &mut self.collectors {
            collector.set_opcode_labels(opcode_labels.clone());
        }
    }

    fn set_capture_metadata(&mut self, metadata: &super::capture::CaptureMetadata) {
        for collector in &mut self.collectors {
            collector.set_capture_metadata(metadata);
        }
    }

    fn sample_count(&self) -> u64 {
        self.collectors
            .iter()
            .map(|collector| collector.sample_count())
            .max()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[derive(Default)]
    struct Calls {
        collected: u64,
        snapshots: u64,
        finished: u64,
        capture_metadata: u64,
    }

    struct RecordingCollector {
        calls: Rc<RefCell<Calls>>,
        snapshots: bool,
    }

    impl Collector for RecordingCollector {
        fn collect(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            _timestamp_us: u64,
            _frame_list: &FrameList,
            _status: ThreadStatus,
        ) -> io::Result<()> {
            self.calls.borrow_mut().collected += 1;
            Ok(())
        }

        fn snapshot(&mut self, _output: &str) -> io::Result<()> {
            self.calls.borrow_mut().snapshots += 1;
            Ok(())
        }

        fn set_capture_metadata(&mut self, _metadata: &super::super::capture::CaptureMetadata) {
            self.calls.borrow_mut().capture_metadata += 1;
        }

        fn supports_snapshot(&self) -> bool {
            self.snapshots
        }

        fn finish(self: Box<Self>) -> io::Result<()> {
            self.calls.borrow_mut().finished += 1;
            Ok(())
        }

        fn sample_count(&self) -> u64 {
            self.calls.borrow().collected
        }
    }

    #[test]
    fn fans_out_and_skips_unsupported_snapshots() {
        let local = Rc::new(RefCell::new(Calls::default()));
        let remote = Rc::new(RefCell::new(Calls::default()));
        let mut collector: Box<dyn Collector> = Box::new(MultiplexCollector::new(vec![
            Box::new(RecordingCollector {
                calls: local.clone(),
                snapshots: true,
            }),
            Box::new(RecordingCollector {
                calls: remote.clone(),
                snapshots: false,
            }),
        ]));

        collector
            .collect(
                1,
                2,
                3,
                &FrameList::owned(Vec::new()),
                ThreadStatus::UNKNOWN,
            )
            .unwrap();
        collector.snapshot("snapshot.svg").unwrap();
        collector.set_capture_metadata(&super::super::capture::CaptureMetadata::default());
        assert_eq!(collector.sample_count(), 1);
        collector.finish().unwrap();

        assert_eq!(local.borrow().collected, 1);
        assert_eq!(remote.borrow().collected, 1);
        assert_eq!(local.borrow().snapshots, 1);
        assert_eq!(remote.borrow().snapshots, 0);
        assert_eq!(local.borrow().capture_metadata, 1);
        assert_eq!(remote.borrow().capture_metadata, 1);
        assert_eq!(local.borrow().finished, 1);
        assert_eq!(remote.borrow().finished, 1);
    }
}
