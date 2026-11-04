//! Perfetto packet encoding for Chrometrace output.
//!
//! The output is a protobuf `Trace` stream. Each packet is encoded as repeated
//! field 1 instead of buffering an outer `Trace` message.

//! See <https://github.com/google/perfetto/tree/main/protos/perfetto/trace>.
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;

use chronon_model::ThreadStatus;
use lru::LruCache;

use super::super::capture::write_capture_metadata_json;
use super::super::capture::CaptureMetadata;
use super::proto::{
    AnnotationValue, ChromeEventBundle, ChromeMetadata, DebugAnnotation, DebugAnnotationName,
    EventCategory, EventName, InternedData, InternedString, PacketData, ProcessDescriptor,
    ThreadDescriptor, TracePacket, TracePacketDefaults, TrackDescriptor, TrackEvent,
    BUILTIN_CLOCK_REALTIME, TRACK_EVENT_TYPE_SLICE_BEGIN, TRACK_EVENT_TYPE_SLICE_END,
};
use super::{FrameKind, FrameMeta};

pub(super) const OUTPUT_BUFFER_SIZE: usize = 256 * 1024;
const PACKET_BUFFER_SIZE: usize = 4 * 1024;
const PACKET_SEQUENCE_ID: u32 = 1;
const TRACE_CLOCK_ID: u32 = 64;
const REALTIME_CLOCK_ID: u32 = 1;
const PROCESS_TRACK_DOMAIN: u64 = 1 << 63;
const MAX_DESCRIBED_PROCESSES: usize = 1_024;

const INCREMENTAL_STATE_CLEARED: u32 = 1;
const NEEDS_INCREMENTAL_STATE: u32 = 2;

#[derive(Clone, Copy)]
#[repr(u64)]
enum Category {
    Python = 1,
    Native,
    ThreadState,
}

impl From<FrameKind> for Category {
    fn from(kind: FrameKind) -> Self {
        match kind {
            FrameKind::Python => Self::Python,
            FrameKind::Native => Self::Native,
            FrameKind::State => Self::ThreadState,
        }
    }
}

#[derive(Clone, Copy)]
#[repr(u64)]
enum Argument {
    File = 1,
    Line,
    Column,
    Module,
    Offset,
    HasGil,
    GilRequested,
    OnCpu,
    HasException,
}

enum ArgumentValue {
    Bool(bool),
    Int(i64),
    Uint(u64),
    InternedString(u64),
}

struct TraceStream<W: Write> {
    output: BufWriter<W>,
    packet_buffer: Vec<u8>,
}

impl<W: Write> TraceStream<W> {
    fn new(output: W) -> Self {
        Self::with_output_capacity(output, OUTPUT_BUFFER_SIZE)
    }

    fn with_output_capacity(output: W, capacity: usize) -> Self {
        Self {
            output: BufWriter::with_capacity(capacity, output),
            packet_buffer: Vec::with_capacity(PACKET_BUFFER_SIZE),
        }
    }

    fn write_packet(&mut self, packet: &TracePacket) -> io::Result<()> {
        // Each packet streams as repeated field 1 instead of buffering an
        // outer `Trace` message (see the module doc comment).
        self.packet_buffer.clear();
        prost::encoding::message::encode(1, packet, &mut self.packet_buffer);
        self.output.write_all(&self.packet_buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

pub(super) struct ThreadTrack {
    uuid: u64,
    last_sample_us: u64,
    stack: Vec<u32>,
}

impl ThreadTrack {
    pub(super) fn last_sample_us(&self) -> u64 {
        self.last_sample_us
    }

    pub(super) fn has_open_stack(&self) -> bool {
        !self.stack.is_empty()
    }

    pub(super) fn sample_end_timestamp(&self, timestamp_us: u64, sample_interval_us: u64) -> u64 {
        // Do not end an open slice before its last sample or more than one
        // interval after it.
        timestamp_us
            .max(self.last_sample_us)
            .min(self.last_sample_us.saturating_add(sample_interval_us))
    }

    pub(super) fn advance_samples(&mut self, sample_interval_us: u64, count: u64) {
        let delta = sample_interval_us.saturating_mul(count);
        self.last_sample_us = self.last_sample_us.saturating_add(delta);
    }
}

pub(super) struct TraceWriter {
    stream: TraceStream<File>,
    start_timestamp_us: u64,
    next_track_uuid: u64,
    frame_iid_base: u64,
    emitted_frames: Vec<bool>,
    described_processes: LruCache<i32, ()>,
    full_filenames: bool,
    pub(super) average_ns: Option<f64>,
    pub(super) first_sample_us: Option<u64>,
}

impl TraceWriter {
    pub(super) fn new(file: File, start_timestamp_us: u64) -> io::Result<Self> {
        let process_capacity = NonZeroUsize::new(MAX_DESCRIBED_PROCESSES)
            .ok_or_else(|| io::Error::other("described process cache capacity must be nonzero"))?;
        let mut writer = Self {
            stream: TraceStream::new(file),
            start_timestamp_us,
            next_track_uuid: 1,
            frame_iid_base: 0,
            emitted_frames: Vec::new(),
            described_processes: LruCache::new(process_capacity),
            full_filenames: false,
            average_ns: None,
            first_sample_us: None,
        };
        writer
            .stream
            .output
            .write_all(&clock_packet(start_timestamp_us, 1))?;
        writer.stream.write_packet(&incremental_state_packet())?;
        Ok(writer)
    }

    pub(super) fn set_full_filenames(&mut self, enabled: bool) {
        self.full_filenames = enabled;
    }

    pub(super) fn write_capture_metadata(&mut self, metadata: &CaptureMetadata) -> io::Result<()> {
        if metadata.is_empty() {
            return Ok(());
        }

        let mut encoded = Vec::new();
        write_capture_metadata_json(&mut encoded, metadata)?;
        let encoded = String::from_utf8(encoded).map_err(io::Error::other)?;
        self.stream.write_packet(&TracePacket {
            data: Some(PacketData::ChromeEvents(ChromeEventBundle {
                metadata: vec![ChromeMetadata {
                    name: Some("chrononCapture".to_owned()),
                    json_value: Some(encoded),
                }],
            })),
            trusted_packet_sequence_id: Some(PACKET_SEQUENCE_ID),
            ..Default::default()
        })
    }

    pub(super) fn describe_thread(
        &mut self,
        process_id: i32,
        thread_id: u64,
        process_name: Option<&str>,
        timestamp_us: u64,
        thread_name: Option<&str>,
    ) -> io::Result<ThreadTrack> {
        // Perfetto thread descriptors require a signed 32-bit TID. Process
        // tracks use the high UUID bit so they cannot collide with thread UUIDs.
        i32::try_from(thread_id).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "thread id exceeds the trace format's signed 32-bit range",
            )
        })?;
        let uuid = self.next_track_uuid;
        let next_track_uuid = uuid
            .checked_add(1)
            .filter(|next| *next < PROCESS_TRACK_DOMAIN)
            .ok_or_else(|| io::Error::other("trace track UUID space exhausted"))?;

        let process_uuid = PROCESS_TRACK_DOMAIN | u64::from(process_id.cast_unsigned());

        if self.described_processes.get(&process_id).is_none() {
            let process_name = process_name
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Process {process_id}"));
            let process = ProcessDescriptor {
                pid: Some(process_id),
                process_name: Some(process_name.clone()),
            };
            let process_track = TrackDescriptor {
                uuid: Some(process_uuid),
                process: Some(process),
                disallow_merging_with_system_tracks: Some(true),
                name: Some(process_name),
                ..Default::default()
            };
            self.write_descriptor(process_track)?;
            self.described_processes.put(process_id, ());
        }

        let track = ThreadTrack {
            uuid,
            last_sample_us: timestamp_us,
            stack: Vec::new(),
        };
        self.write_thread_descriptor(process_id, thread_id, &track, thread_name)?;
        self.next_track_uuid = next_track_uuid;
        Ok(track)
    }

    pub(super) fn write_thread_descriptor(
        &mut self,
        process_id: i32,
        thread_id: u64,
        track: &ThreadTrack,
        thread_name: Option<&str>,
    ) -> io::Result<()> {
        let tid = i32::try_from(thread_id).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "thread id exceeds the trace format's signed 32-bit range",
            )
        })?;
        let thread_name = thread_name
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Thread-{thread_id}"));
        let process_uuid = PROCESS_TRACK_DOMAIN | u64::from(process_id.cast_unsigned());
        let thread = ThreadDescriptor {
            pid: Some(process_id),
            tid: Some(tid),
            thread_name: Some(thread_name.clone()),
            legacy_sort_index: Some(if tid == process_id { 0 } else { tid }),
        };
        let thread_track = TrackDescriptor {
            uuid: Some(track.uuid),
            parent_uuid: Some(process_uuid),
            thread: Some(thread),
            disallow_merging_with_system_tracks: Some(true),
            name: Some(thread_name),
            ..Default::default()
        };
        self.write_descriptor(thread_track)?;
        Ok(())
    }

    pub(super) fn record_stack(
        &mut self,
        frames: &[FrameMeta],
        track: &mut ThreadTrack,
        timestamp_us: u64,
        sample_interval_us: u64,
        stack: &[u32],
        status: ThreadStatus,
    ) -> io::Result<()> {
        // Clamp regressions to the prior timestamp. A gap longer than one
        // interval closes the old stack before the new sample begins.
        let timestamp_us = timestamp_us.max(track.last_sample_us);
        let previous_end_us = track.last_sample_us.saturating_add(sample_interval_us);
        if previous_end_us < timestamp_us && track.has_open_stack() {
            self.transition_stack(frames, track, previous_end_us, &[], status)?;
        }
        self.transition_stack(frames, track, timestamp_us, stack, status)?;
        track.last_sample_us = timestamp_us;
        Ok(())
    }

    pub(super) fn close_track(
        &mut self,
        track: &ThreadTrack,
        sample_interval_us: u64,
    ) -> io::Result<()> {
        let timestamp_us = track.last_sample_us().saturating_add(sample_interval_us);
        Self::write_track_end(
            self.start_timestamp_us,
            &mut self.stream,
            track,
            timestamp_us,
            self.average_ns.is_some(),
        )
    }

    pub(super) fn reset_track(
        &mut self,
        track: &mut ThreadTrack,
        timestamp_us: u64,
    ) -> io::Result<()> {
        Self::write_track_end(
            self.start_timestamp_us,
            &mut self.stream,
            track,
            timestamp_us,
            self.average_ns.is_some(),
        )?;
        track.stack.clear();
        track.last_sample_us = timestamp_us;
        Ok(())
    }

    pub(super) fn reset_incremental_state(&mut self) -> io::Result<()> {
        // Move the frame IID base forward before clearing first-use state so a
        // new interner cannot reuse identifiers from the prior epoch.
        self.frame_iid_base = self
            .frame_iid_base
            .checked_add(self.emitted_frames.len() as u64)
            .ok_or_else(|| io::Error::other("trace frame IID space exhausted"))?;
        self.emitted_frames.clear();
        self.stream.write_packet(&incremental_state_packet())
    }

    pub(super) fn append_snapshot_end<'a, W: Write>(
        &self,
        output: W,
        tracks: impl Iterator<Item = &'a ThreadTrack>,
        sample_interval_us: u64,
    ) -> io::Result<()> {
        let mut stream = TraceStream::with_output_capacity(output, PACKET_BUFFER_SIZE);
        for track in tracks {
            let timestamp_us = track.last_sample_us().saturating_add(sample_interval_us);
            Self::write_track_end(
                self.start_timestamp_us,
                &mut stream,
                track,
                timestamp_us,
                self.average_ns.is_some(),
            )?;
        }
        stream.flush()
    }

    pub(super) fn update_clock(&mut self) -> io::Result<()> {
        self.stream.flush()?;
        if let Some(average) = self.average_ns {
            let file = self.stream.output.get_mut();
            file.rewind()?;
            let result = file.write_all(&clock_packet(
                self.first_sample_us.unwrap_or(self.start_timestamp_us),
                average.round().max(1.0) as u64,
            ));
            file.seek(SeekFrom::End(0))?;
            result?;
        }
        Ok(())
    }

    fn write_descriptor(&mut self, descriptor: TrackDescriptor) -> io::Result<()> {
        self.stream.write_packet(&TracePacket {
            data: Some(PacketData::TrackDescriptor(descriptor)),
            trusted_packet_sequence_id: Some(PACKET_SEQUENCE_ID),
            ..Default::default()
        })
    }

    fn transition_stack(
        &mut self,
        frames: &[FrameMeta],
        track: &mut ThreadTrack,
        timestamp_us: u64,
        next_stack: &[u32],
        status: ThreadStatus,
    ) -> io::Result<()> {
        // Stacks are root first. Close the old tail and open the new tail after
        // their longest common root prefix.
        let shared_depth = track
            .stack
            .iter()
            .zip(next_stack)
            .take_while(|(current, next)| current == next)
            .count();

        for _ in shared_depth..track.stack.len() {
            self.write_slice_end(track.uuid, timestamp_us)?;
        }
        track.stack.truncate(shared_depth);

        for &frame_index in &next_stack[shared_depth..] {
            self.write_slice_begin(
                &frames[frame_index as usize],
                frame_index,
                track.uuid,
                timestamp_us,
                status,
            )?;
            track.stack.push(frame_index);
        }
        Ok(())
    }

    fn write_slice_begin(
        &mut self,
        frame: &FrameMeta,
        frame_index: u32,
        track_uuid: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> io::Result<()> {
        let global_frame_index = self.frame_iid_base + u64::from(frame_index);
        let name_iid = global_frame_index + 1;
        let frame_position = frame_index as usize;
        // Perfetto requires interned names and strings on their first use in an
        // incremental-state epoch.
        let first_use = self
            .emitted_frames
            .get(frame_position)
            .is_none_or(|emitted| !emitted);
        let mut interned = first_use.then(InternedData::default);

        if let Some(data) = interned.as_mut() {
            data.event_names.push(EventName {
                iid: Some(name_iid),
                name: Some(frame.name.to_string()),
            });
        }

        let mut annotations = Vec::with_capacity(8);
        for (value, basename_start, argument) in [
            (
                frame.file.as_deref(),
                frame.file_basename_start,
                Argument::File,
            ),
            (
                frame.module.as_deref(),
                frame.module_basename_start,
                Argument::Module,
            ),
        ] {
            let Some(value) = value else {
                continue;
            };
            let iid = argument
                .frame_string_iid(global_frame_index)
                .ok_or_else(|| io::Error::other("non-string frame argument"))?;
            if let Some(data) = interned.as_mut() {
                data.debug_annotation_string_values.push(InternedString {
                    iid: Some(iid),
                    str: Some(self.display_path(value, basename_start).as_bytes().to_vec()),
                });
            }
            annotations.push(ArgumentValue::InternedString(iid).encode(argument));
        }
        if let Some(line) = frame.line {
            annotations.push(ArgumentValue::Int(i64::from(line)).encode(Argument::Line));
        }
        if let Some(column) = frame.col {
            annotations.push(ArgumentValue::Int(i64::from(column)).encode(Argument::Column));
        }
        if let Some(offset) = frame.offset {
            annotations.push(ArgumentValue::Uint(offset).encode(Argument::Offset));
        }
        annotations.extend([
            ArgumentValue::Bool(status.contains(ThreadStatus::HAS_GIL)).encode(Argument::HasGil),
            ArgumentValue::Bool(status.contains(ThreadStatus::GIL_REQUESTED))
                .encode(Argument::GilRequested),
            ArgumentValue::Bool(status.contains(ThreadStatus::ON_CPU)).encode(Argument::OnCpu),
            ArgumentValue::Bool(status.contains(ThreadStatus::HAS_EXCEPTION))
                .encode(Argument::HasException),
        ]);

        let event = TrackEvent {
            category_iids: vec![Category::from(frame.kind) as u64],
            type_: Some(TRACK_EVENT_TYPE_SLICE_BEGIN),
            track_uuid: Some(track_uuid),
            debug_annotations: annotations,
            name_iid: Some(name_iid),
        };
        self.write_event(timestamp_us, event, interned)?;

        if first_use {
            if self.emitted_frames.len() <= frame_position {
                self.emitted_frames.resize(frame_position + 1, false);
            }
            self.emitted_frames[frame_position] = true;
        }
        Ok(())
    }

    fn write_slice_end(&mut self, track_uuid: u64, timestamp_us: u64) -> io::Result<()> {
        self.write_event(timestamp_us, slice_end_event(track_uuid), None)
    }

    fn write_event(
        &mut self,
        timestamp_us: u64,
        event: TrackEvent,
        interned_data: Option<InternedData>,
    ) -> io::Result<()> {
        self.stream.write_packet(&event_packet(
            self.start_timestamp_us,
            timestamp_us,
            event,
            interned_data,
            self.average_ns.is_some(),
        ))
    }

    fn write_track_end<W: Write>(
        start_timestamp_us: u64,
        stream: &mut TraceStream<W>,
        track: &ThreadTrack,
        timestamp_us: u64,
        count_clock: bool,
    ) -> io::Result<()> {
        for _ in &track.stack {
            stream.write_packet(&event_packet(
                start_timestamp_us,
                timestamp_us,
                slice_end_event(track.uuid),
                None,
                count_clock,
            ))?;
        }
        Ok(())
    }

    fn display_path<'a>(&self, value: &'a str, basename_start: usize) -> &'a str {
        if self.full_filenames {
            value
        } else {
            &value[basename_start..]
        }
    }
}

impl ArgumentValue {
    fn encode(self, name: Argument) -> DebugAnnotation {
        let value = match self {
            Self::Bool(value) => AnnotationValue::BoolValue(value),
            Self::Int(value) => AnnotationValue::IntValue(value),
            Self::Uint(value) => AnnotationValue::UintValue(value),
            Self::InternedString(iid) => AnnotationValue::StringValueIid(iid),
        };
        DebugAnnotation {
            name_iid: Some(name as u64),
            value: Some(value),
        }
    }
}

impl Argument {
    fn frame_string_iid(self, frame_index: u64) -> Option<u64> {
        let slot = match self {
            Self::File => 1,
            Self::Module => 2,
            _ => return None,
        };
        Some(frame_index * 2 + slot)
    }
}

fn event_packet(
    start_timestamp_us: u64,
    timestamp_us: u64,
    event: TrackEvent,
    interned_data: Option<InternedData>,
    count_clock: bool,
) -> TracePacket {
    TracePacket {
        timestamp: Some(
            timestamp_us
                .saturating_sub(start_timestamp_us)
                .saturating_mul(if count_clock { 1 } else { 1_000 }),
        ),
        interned_data,
        sequence_flags: Some(NEEDS_INCREMENTAL_STATE),
        data: Some(PacketData::TrackEvent(event)),
        trusted_packet_sequence_id: Some(PACKET_SEQUENCE_ID),
        ..Default::default()
    }
}

fn slice_end_event(track_uuid: u64) -> TrackEvent {
    TrackEvent {
        type_: Some(TRACK_EVENT_TYPE_SLICE_END),
        track_uuid: Some(track_uuid),
        ..Default::default()
    }
}

fn clock_packet(timestamp_us: u64, multiplier_ns: u64) -> [u8; 40] {
    // Ten-byte uint64 varints keep the clock header fixed-size for in-place updates.
    let mut packet = [0; 40];
    // Trace.packet -> clock_snapshot -> clocks[0]: id, timestamp, unit_multiplier_ns.
    packet[..11].copy_from_slice(&[10, 38, 50, 34, 10, 15, 8, TRACE_CLOCK_ID as u8, 16, 0, 32]);
    packet[21..26].copy_from_slice(&[10, 13, 8, REALTIME_CLOCK_ID as u8, 16]);
    packet[36..].copy_from_slice(&[
        16,
        BUILTIN_CLOCK_REALTIME as u8,
        80,
        PACKET_SEQUENCE_ID as u8,
    ]);
    let timestamp_ns = timestamp_us.saturating_mul(1_000);
    for (offset, mut value) in [(11, multiplier_ns), (26, timestamp_ns)] {
        for byte in &mut packet[offset..offset + 9] {
            *byte = (value as u8 & 0x7f) | 0x80;
            value >>= 7;
        }
        packet[offset + 9] = value as u8;
    }
    packet
}

fn incremental_state_packet() -> TracePacket {
    let categories = [
        (Category::Python, "python"),
        (Category::Native, "native"),
        (Category::ThreadState, "thread_state"),
    ]
    .into_iter()
    .map(|(category, name)| EventCategory {
        iid: Some(category as u64),
        name: Some(name.to_owned()),
    })
    .collect();
    let argument_names = [
        (Argument::File, "file"),
        (Argument::Line, "line"),
        (Argument::Column, "col"),
        (Argument::Module, "module"),
        (Argument::Offset, "offset"),
        (Argument::HasGil, "has_gil"),
        (Argument::GilRequested, "gil_requested"),
        (Argument::OnCpu, "on_cpu"),
        (Argument::HasException, "has_exception"),
    ]
    .into_iter()
    .map(|(argument, name)| DebugAnnotationName {
        iid: Some(argument as u64),
        name: Some(name.to_owned()),
    })
    .collect();

    let interned_data = InternedData {
        event_categories: categories,
        debug_annotation_names: argument_names,
        ..Default::default()
    };
    let defaults = TracePacketDefaults {
        timestamp_clock_id: Some(TRACE_CLOCK_ID),
    };

    TracePacket {
        interned_data: Some(interned_data),
        sequence_flags: Some(INCREMENTAL_STATE_CLEARED),
        trace_packet_defaults: Some(defaults),
        trusted_packet_sequence_id: Some(PACKET_SEQUENCE_ID),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{TracePacket, TraceStream};

    #[test]
    fn fixed_clock_header_round_trips_varint_boundaries() {
        use protobuf::Message;
        for value in [1, 127, 128, 16_383, 16_384, u64::MAX] {
            let bytes = super::clock_packet(value, value);
            let trace = perfetto_protos::trace::Trace::parse_from_bytes(&bytes).unwrap();
            assert_eq!(trace.packet[0].trusted_packet_sequence_id(), 1);
            let clock = trace.packet[0].clock_snapshot();
            assert_eq!(clock.clocks[0].clock_id(), 64);
            assert_eq!(clock.clocks[0].unit_multiplier_ns(), value);
            assert_eq!(clock.clocks[1].timestamp(), value.saturating_mul(1_000));
        }
    }

    #[test]
    fn packet_buffer_is_reused() {
        // GIVEN
        let mut stream = TraceStream::new(std::io::sink());
        let packet = TracePacket {
            timestamp: Some(1),
            ..Default::default()
        };
        stream.write_packet(&packet).unwrap();
        let capacity = stream.packet_buffer.capacity();

        // WHEN
        for _ in 0..8 {
            stream.write_packet(&packet).unwrap();
        }

        // THEN
        assert_eq!(stream.packet_buffer.capacity(), capacity);
    }
}
