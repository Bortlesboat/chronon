//! Gecko JSON serialization.

use super::*;

impl GeckoCollector {
    pub(super) fn write_json(&self, writer: &mut impl Write) -> std::io::Result<()> {
        self.write_meta(writer)?;
        write!(writer, r#""libs":[],"#)?;
        self.write_threads(writer)?;
        write!(writer, r#""pages":[],"#)?;
        self.write_shared(writer)?;
        write!(writer, r"}}")?;
        Ok(())
    }

    fn write_meta(&self, writer: &mut impl Write) -> std::io::Result<()> {
        let (arch, platform) = platform_info();
        let cpu_count = std::thread::available_parallelism()
            .map(std::num::NonZero::get)
            .unwrap_or(1);

        write!(
            writer,
            r#"{{"meta":{{"interval":{},"#,
            self.sample_interval_ms
        )?;
        write!(writer, r#""startTime":{},"#, self.start_time_ms)?;
        write!(writer, r#""abi":"{arch}","#)?;
        write!(writer, r#""misc":"Python profiler","#)?;
        write!(writer, r#""oscpu":"{arch}","#)?;
        write!(writer, r#""platform":"{platform}","#)?;
        write!(writer, r#""processType":0,"#)?;

        write_categories(writer)?;

        write!(writer, r#""stackwalk":0,"#)?;
        write!(writer, r#""toolkit":"","#)?;
        write!(writer, r#""version":{GECKO_FORMAT_VERSION},"#)?;
        write!(
            writer,
            r#""preprocessedProfileVersion":{GECKO_PREPROCESSED_VERSION},"#
        )?;
        write!(writer, r#""appBuildID":"","#)?;
        write!(writer, r#""physicalCPUs":{cpu_count},"#)?;
        write!(writer, r#""logicalCPUs":{cpu_count},"#)?;
        write!(writer, r#""CPUName":"","#)?;
        write!(writer, r#""product":"Python","#)?;
        write!(writer, r#""symbolicated":true,"#)?;

        Self::write_marker_schema(writer)?;
        write!(writer, r",")?;

        write!(writer, r#""importedFrom":"Chronon Sampling Profiler","#)?;
        write!(
            writer,
            r#""extensions":{{"id":[],"name":[],"baseURL":[],"length":0}}"#
        )?;

        // Non-standard key preserved so the profile stays self-describing; the
        // Firefox Profiler ignores meta keys it doesn't recognize.
        if !self.capture_metadata.is_empty() {
            write!(writer, r#","chrononCapture":"#)?;
            write_capture_metadata_json(writer, &self.capture_metadata)?;
        }

        write!(writer, r"}},")?;

        Ok(())
    }

    fn write_threads(&self, writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""threads":["#)?;
        // Keep process groups stable, with the main thread first in each group.
        let mut threads: Vec<_> = self.threads.values().collect();
        threads.sort_unstable_by_key(|thread| {
            (thread.data.pid, !thread.data.is_main, thread.data.tid)
        });

        let intervals = self.capture_metadata.process_intervals_ns();
        let mut thread_sep = Separator::default();
        for thread in threads {
            thread_sep.next(writer)?;
            self.write_thread(
                writer,
                &thread.data,
                thread.spool.as_ref(),
                thread.has_non_default_weight,
                intervals.get(&thread.data.pid).map_or(1.0, |interval| {
                    interval / (self.sample_interval_ms * 1_000_000.0)
                }),
            )?;
        }
        write!(writer, r"],")?;
        Ok(())
    }

    fn write_shared(&self, writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""shared":{{"stringArray":["#)?;
        write_elements(writer, &self.strings.strings, |writer, s| {
            writer.write_all(b"\"")?;
            write_escaped_json(writer, s)?;
            writer.write_all(b"\"")
        })?;
        write!(writer, r"],")?;
        write!(
            writer,
            r#""sources":{{"length":0,"uuid":[],"filename":[]}}"#
        )?;
        write!(writer, r"}}")?;
        Ok(())
    }

    fn write_marker_schema(writer: &mut impl Write) -> std::io::Result<()> {
        write!(writer, r#""markerSchema":[]"#)?;
        Ok(())
    }

    fn write_thread(
        &self,
        writer: &mut impl Write,
        thread: &InternalThreadData,
        spool: Option<&ThreadSpool<SampleRecord>>,
        has_non_default_weight: bool,
        weight_scale: f64,
    ) -> std::io::Result<()> {
        let process_name = self.process_names.get(thread.pid).unwrap_or("Process");
        write!(writer, r#"{{"name":""#)?;
        if let Some(name) = self.capture_metadata.thread_name(thread.pid, thread.tid) {
            write_escaped_json(writer, name)?;
        } else if thread.is_main {
            Self::write_process_display_name(writer, process_name, thread.pid)?;
        } else {
            write_escaped_json(writer, &thread.name)?;
        }
        write!(writer, r#"","#)?;
        write!(writer, r#""isMainThread":{},"#, thread.is_main)?;
        write!(writer, r#""processStartupTime":0,"#)?;
        write!(writer, r#""processShutdownTime":null,"#)?;
        write!(writer, r#""registerTime":0,"#)?;
        write!(writer, r#""unregisterTime":null,"#)?;
        write!(writer, r#""pausedRanges":[],"#)?;
        write!(writer, r#""pid":"{}","#, thread.pid)?;
        write!(writer, r#""tid":{},"#, thread.tid)?;
        write!(writer, r#""processType":"default","#)?;
        write!(writer, r#""processName":""#)?;
        Self::write_process_display_name(writer, process_name, thread.pid)?;
        write!(writer, r#"","#)?;

        Self::write_samples_table(
            writer,
            thread.sample_len,
            spool,
            has_non_default_weight,
            weight_scale,
        )?;
        Self::write_stack_table(writer, thread)?;
        Self::write_frame_table(writer, thread)?;
        Self::write_func_table(writer, thread)?;
        Self::write_resource_table(writer, thread)?;

        write!(
            writer,
            r#""nativeSymbols":{{"libIndex":[],"address":[],"name":[],"functionSize":[],"length":0}},"#
        )?;

        Self::write_markers_table(writer, thread)?;

        Ok(())
    }

    /// Stream one thread's columnar sample table from its spool.
    fn write_samples_table(
        writer: &mut impl Write,
        sample_len: usize,
        spool: Option<&ThreadSpool<SampleRecord>>,
        has_non_default_weight: bool,
        weight_scale: f64,
    ) -> std::io::Result<()> {
        // Gecko uses parallel columns. Stream stacks once while staging the
        // time and optional weight columns, then copy those columns in order.
        write!(writer, r#""samples":{{"stack":["#)?;
        let mut stack_sep = Separator::default();
        let delta_sidecar = spool.map(|spool| sidecar_path(spool.path(), "time_deltas.json"));
        let weight_sidecar = spool
            .filter(|_| has_non_default_weight || weight_scale != 1.0)
            .map(|spool| sidecar_path(spool.path(), "weights.json"));
        let mut delta_writer = match delta_sidecar.as_ref() {
            Some(path) => Some(BufWriter::with_capacity(
                IO_BUF_CAPACITY,
                File::create(path)?,
            )),
            None => None,
        };
        let mut weight_writer = match weight_sidecar.as_ref() {
            Some(path) => Some(BufWriter::with_capacity(
                IO_BUF_CAPACITY,
                File::create(path)?,
            )),
            None => None,
        };
        let mut delta_sep = Separator::default();
        let mut weight_sep = Separator::default();
        let mut row_count = 0u64;
        let record_count = match spool {
            Some(spool) => spool.for_each_record(|record| {
                for (delta_us, weight) in record.rows() {
                    stack_sep.next(writer)?;
                    match record.stack_idx {
                        Some(v) => write!(writer, "{v}")?,
                        None => writer.write_all(b"null")?,
                    }

                    if let Some(delta_writer) = delta_writer.as_mut() {
                        delta_sep.next(delta_writer)?;
                        Self::write_millis_from_us(delta_writer, delta_us)?;
                    }

                    if let Some(weight_writer) = weight_writer.as_mut() {
                        weight_sep.next(weight_writer)?;
                        write!(weight_writer, "{}", weight as f64 * weight_scale)?;
                    }

                    row_count += 1;
                }
                Ok(())
            })?,
            None => 0,
        };

        if let Some(delta_writer) = delta_writer.as_mut() {
            delta_writer.flush()?;
        }
        if let Some(weight_writer) = weight_writer.as_mut() {
            weight_writer.flush()?;
        }

        write!(writer, r#"],"timeDeltas":["#)?;
        if let Some(path) = delta_sidecar.as_ref() {
            stream_file(writer, path)?;
            remove_file_quiet(path);
        }

        if let Some(path) = weight_sidecar.as_ref() {
            write!(writer, r#"],"weight":["#)?;
            stream_file(writer, path)?;
            write!(writer, "]")?;
            remove_file_quiet(path);
        } else {
            write!(writer, r#"],"weight":null"#)?;
        }

        debug_assert_eq!(
            record_count, sample_len,
            "spool records vs sample_len mismatch"
        );
        write!(writer, r#","weightType":"samples","length":{row_count}}},"#)?;
        Ok(())
    }

    #[inline]
    /// Write an exact microsecond value as milliseconds with at most three
    /// fractional digits.
    fn write_millis_from_us(writer: &mut impl Write, micros: u64) -> io::Result<()> {
        let whole = micros / 1000;
        let frac = micros % 1000;
        if frac == 0 {
            write!(writer, "{whole}")
        } else if frac.is_multiple_of(100) {
            write!(writer, "{whole}.{}", frac / 100)
        } else if frac.is_multiple_of(10) {
            write!(writer, "{whole}.{:02}", frac / 10)
        } else {
            write!(writer, "{whole}.{frac:03}")
        }
    }

    pub(super) fn write_stack_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.stack_table;
        write!(writer, r#""stackTable":{{"frame":["#)?;
        write_display_array(writer, table.frames())?;
        write!(writer, r#"],"category":["#)?;
        write_display_array(writer, table.categories())?;
        write!(writer, r#"],"subcategory":["#)?;
        write_repeated(writer, DEFAULT_SUBCATEGORY, table.len())?;
        write!(writer, r#"],"prefix":["#)?;
        write_option_display_array(writer, table.prefixes())?;
        write!(writer, r#"],"length":{}}},"#, table.len())?;
        Ok(())
    }

    pub(super) fn write_frame_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.frame_table;
        let frame_count = table.len();
        write!(writer, r#""frameTable":{{"address":["#)?;
        write_option_display_array(writer, table.addresses())?;
        write!(writer, r#"],"inlineDepth":["#)?;
        write_repeated(writer, 0, frame_count)?;
        write!(writer, r#"],"category":["#)?;
        write_display_array(writer, table.categories())?;
        write!(writer, r#"],"subcategory":["#)?;
        write_repeated(writer, DEFAULT_SUBCATEGORY, frame_count)?;
        write!(writer, r#"],"func":["#)?;
        write_display_array(writer, table.funcs())?;
        write!(writer, r#"],"nativeSymbol":["#)?;
        write_repeated(writer, "null", frame_count)?;
        write!(writer, r#"],"innerWindowID":["#)?;
        write_repeated(writer, "null", frame_count)?;
        write!(writer, r#"],"implementation":["#)?;
        write_repeated(writer, "null", frame_count)?;
        write!(writer, r#"],"line":["#)?;
        write_option_display_array(writer, table.lines())?;
        write!(writer, r#"],"column":["#)?;
        write_option_display_array(writer, table.columns())?;
        write!(writer, r#"],"optimizations":["#)?;
        write_repeated(writer, "null", frame_count)?;
        write!(writer, r#"],"length":{frame_count}}},"#)?;
        Ok(())
    }

    pub(super) fn write_func_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.func_table;
        let func_count = table.len();
        write!(writer, r#""funcTable":{{"name":["#)?;
        write_display_array(writer, table.names())?;
        write!(writer, r#"],"isJS":["#)?;
        write_display_array(writer, table.is_js())?;
        write!(writer, r#"],"relevantForJS":["#)?;
        write_display_array(writer, table.is_js())?;
        write!(writer, r#"],"resource":["#)?;
        write_option_display_array(writer, table.resources())?;
        write!(writer, r#"],"fileName":["#)?;
        write_option_display_array(writer, table.filenames())?;
        write!(writer, r#"],"lineNumber":["#)?;
        write_option_display_array(writer, table.line_numbers())?;
        write!(writer, r#"],"columnNumber":["#)?;
        write_option_display_array(writer, table.column_numbers())?;
        write!(writer, r#"],"length":{func_count}}},"#)?;
        Ok(())
    }

    pub(super) fn write_resource_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.resource_table;
        let resource_count = table.len();
        write!(writer, r#""resourceTable":{{"lib":["#)?;
        write_repeated(writer, "null", resource_count)?;
        write!(writer, r#"],"name":["#)?;
        write_display_array(writer, table.names())?;
        write!(writer, r#"],"host":["#)?;
        write_repeated(writer, "null", resource_count)?;
        write!(writer, r#"],"type":["#)?;
        write_display_array(writer, table.types())?;
        write!(writer, r#"],"length":{resource_count}}},"#)?;
        Ok(())
    }

    pub(super) fn write_markers_table(
        writer: &mut impl Write,
        thread: &InternalThreadData,
    ) -> std::io::Result<()> {
        let table = &thread.marker_table;
        write!(writer, r#""markers":{{"name":["#)?;
        write_display_array(writer, table.names())?;
        write!(writer, r#"],"startTime":["#)?;
        write_display_array(writer, table.start_times())?;
        write!(writer, r#"],"endTime":["#)?;
        write_display_array(writer, table.end_times())?;
        write!(writer, r#"],"phase":["#)?;
        write_display_array(writer, table.phases())?;
        write!(writer, r#"],"category":["#)?;
        write_display_array(writer, table.categories())?;
        write!(writer, r#"],"data":["#)?;
        write_elements(writer, table.data(), Self::write_marker_data)?;
        write!(writer, r#"],"length":{}}}}}"#, table.len())?;
        Ok(())
    }

    fn write_marker_data(
        writer: &mut impl Write,
        data: &InternalMarkerData,
    ) -> std::io::Result<()> {
        let InternalMarkerData {
            marker_type,
            duration,
            tid,
        } = data;
        write!(
            writer,
            r#"{{"type":"{marker_type}","duration":{duration},"tid":{tid}}}"#
        )?;
        Ok(())
    }

    fn write_process_display_name(
        writer: &mut impl Write,
        process_name: &str,
        pid: i32,
    ) -> io::Result<()> {
        write_escaped_json(writer, process_name)?;
        write!(writer, " ({pid})")
    }
}
