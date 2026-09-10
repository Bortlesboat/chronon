//! Perfetto packet encoding for Chrometrace output.
//!
//! The output is a protobuf `Trace` stream. Each packet is encoded as repeated
//! field 1 instead of buffering an outer `Trace` message.

//! See <https://github.com/google/perfetto/tree/main/protos/perfetto/trace>.
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::num::NonZeroUsize;

use chronon_process::ThreadStatus;
use lru::LruCache;
use perfetto_protos::builtin_clock::BuiltinClock;
use perfetto_protos::chrome_trace_event::{chrome_metadata, ChromeEventBundle, ChromeMetadata};
use perfetto_protos::clock_snapshot::{clock_snapshot::Clock, ClockSnapshot};
use perfetto_protos::debug_annotation::{debug_annotation, DebugAnnotation, DebugAnnotationName};
use perfetto_protos::interned_data::InternedData;
use perfetto_protos::process_descriptor::ProcessDescriptor;
use perfetto_protos::profile_common::InternedString;
use perfetto_protos::thread_descriptor::ThreadDescriptor;
use perfetto_protos::trace_packet::{
    trace_packet::{Data as PacketData, Optional_trusted_packet_sequence_id as SequenceId},
    TracePacket,
};
use perfetto_protos::trace_packet_defaults::TracePacketDefaults;
use perfetto_protos::track_descriptor::{
    track_descriptor::Static_or_dynamic_name as TrackName, TrackDescriptor,
};
use perfetto_protos::track_event::{track_event, EventCategory, EventName, TrackEvent};
use protobuf::{CodedOutputStream, EnumOrUnknown, MessageField};

use super::super::capture::write_capture_metadata_json;
use super::super::capture::CaptureMetadata;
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
        self.packet_buffer.clear();
        {
            let mut protobuf = CodedOutputStream::vec(&mut self.packet_buffer);
            protobuf
                .write_message(1, packet)
                .and_then(|()| protobuf.flush())
                .map_err(io::Error::other)?;
        }
        self.output.write_all(&self.packet_buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

pub(super) struct ThreadTrack {
    uuid: u64,
    last_sample_us: Option<u64>,
    stack: Vec<u32>,
}

impl ThreadTrack {
    pub(super) fn last_sample_us(&self) -> u64 {
        self.last_sample_us
            .expect("stored thread track has at least one sample")
    }

    pub(super) fn has_open_stack(&self) -> bool {
        !self.stack.is_empty()
    }

    pub(super) fn sample_end_timestamp(&self, timestamp_us: u64, sample_interval_us: u64) -> u64 {
        // Do not end an open slice before its last sample or more than one
        // interval after it.
        self.last_sample_us.map_or(timestamp_us, |previous| {
            timestamp_us
                .max(previous)
                .min(previous.saturating_add(sample_interval_us))
        })
    }

    pub(super) fn advance_samples(&mut self, sample_interval_us: u64, count: u64) {
        let delta = sample_interval_us.saturating_mul(count);
        self.last_sample_us = Some(self.last_sample_us().saturating_add(delta));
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
        };
        writer
            .stream
            .write_packet(&initial_packet(start_timestamp_us))?;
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
                    value: Some(chrome_metadata::Value::JsonValue(encoded)),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            optional_trusted_packet_sequence_id: Some(SequenceId::TrustedPacketSequenceId(
                PACKET_SEQUENCE_ID,
            )),
            ..Default::default()
        })
    }

    pub(super) fn describe_thread(
        &mut self,
        process_id: i32,
        thread_id: u64,
        process_name: Option<&str>,
    ) -> io::Result<ThreadTrack> {
        // Perfetto thread descriptors require a signed 32-bit TID. Process
        // tracks use the high UUID bit so they cannot collide with thread UUIDs.
        let tid = i32::try_from(thread_id).map_err(|_| {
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
                ..Default::default()
            };
            let process_track = TrackDescriptor {
                uuid: Some(process_uuid),
                process: MessageField::some(process),
                disallow_merging_with_system_tracks: Some(true),
                static_or_dynamic_name: Some(TrackName::Name(process_name)),
                ..Default::default()
            };
            self.write_descriptor(process_track)?;
            self.described_processes.put(process_id, ());
        }

        let thread_name = format!("Thread-{thread_id}");
        let thread = ThreadDescriptor {
            pid: Some(process_id),
            tid: Some(tid),
            thread_name: Some(thread_name.clone()),
            legacy_sort_index: Some(if tid == process_id { 0 } else { tid }),
            ..Default::default()
        };
        let thread_track = TrackDescriptor {
            uuid: Some(uuid),
            parent_uuid: Some(process_uuid),
            thread: MessageField::some(thread),
            disallow_merging_with_system_tracks: Some(true),
            static_or_dynamic_name: Some(TrackName::Name(thread_name)),
            ..Default::default()
        };
        self.write_descriptor(thread_track)?;
        self.next_track_uuid = next_track_uuid;

        Ok(ThreadTrack {
            uuid,
            last_sample_us: None,
            stack: Vec::new(),
        })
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
        let timestamp_us = track
            .last_sample_us
            .map_or(timestamp_us, |previous| timestamp_us.max(previous));
        let previous_end_us = track
            .last_sample_us
            .map(|previous| previous.saturating_add(sample_interval_us));
        if let Some(previous_end_us) =
            previous_end_us.filter(|end| *end < timestamp_us && track.has_open_stack())
        {
            self.transition_stack(frames, track, previous_end_us, &[], status)?;
        }
        self.transition_stack(frames, track, timestamp_us, stack, status)?;
        track.last_sample_us = Some(timestamp_us);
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
        )?;
        track.stack.clear();
        track.last_sample_us = Some(timestamp_us);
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
            Self::write_track_end(self.start_timestamp_us, &mut stream, track, timestamp_us)?;
        }
        stream.flush()
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }

    fn write_descriptor(&mut self, descriptor: TrackDescriptor) -> io::Result<()> {
        self.stream.write_packet(&TracePacket {
            data: Some(PacketData::TrackDescriptor(descriptor)),
            optional_trusted_packet_sequence_id: Some(SequenceId::TrustedPacketSequenceId(
                PACKET_SEQUENCE_ID,
            )),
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
        let mut interned = first_use.then(InternedData::new);

        if let Some(data) = interned.as_mut() {
            data.event_names.push(EventName {
                iid: Some(name_iid),
                name: Some(frame.name.to_string()),
                ..Default::default()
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
                    ..Default::default()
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
            type_: Some(EnumOrUnknown::new(track_event::Type::TYPE_SLICE_BEGIN)),
            track_uuid: Some(track_uuid),
            debug_annotations: annotations,
            name_field: Some(track_event::Name_field::NameIid(name_iid)),
            ..Default::default()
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
        ))
    }

    fn write_track_end<W: Write>(
        start_timestamp_us: u64,
        stream: &mut TraceStream<W>,
        track: &ThreadTrack,
        timestamp_us: u64,
    ) -> io::Result<()> {
        for _ in &track.stack {
            stream.write_packet(&event_packet(
                start_timestamp_us,
                timestamp_us,
                slice_end_event(track.uuid),
                None,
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
            Self::Bool(value) => debug_annotation::Value::BoolValue(value),
            Self::Int(value) => debug_annotation::Value::IntValue(value),
            Self::Uint(value) => debug_annotation::Value::UintValue(value),
            Self::InternedString(iid) => debug_annotation::Value::StringValueIid(iid),
        };
        DebugAnnotation {
            name_field: Some(debug_annotation::Name_field::NameIid(name as u64)),
            value: Some(value),
            ..Default::default()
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
) -> TracePacket {
    TracePacket {
        timestamp: Some(
            timestamp_us
                .saturating_sub(start_timestamp_us)
                .saturating_mul(1_000),
        ),
        interned_data: MessageField::from_option(interned_data),
        sequence_flags: Some(NEEDS_INCREMENTAL_STATE),
        data: Some(PacketData::TrackEvent(event)),
        optional_trusted_packet_sequence_id: Some(SequenceId::TrustedPacketSequenceId(
            PACKET_SEQUENCE_ID,
        )),
        ..Default::default()
    }
}

fn slice_end_event(track_uuid: u64) -> TrackEvent {
    TrackEvent {
        type_: Some(EnumOrUnknown::new(track_event::Type::TYPE_SLICE_END)),
        track_uuid: Some(track_uuid),
        ..Default::default()
    }
}

fn initial_packet(start_timestamp_us: u64) -> TracePacket {
    let mut packet = incremental_state_packet();
    packet.data = Some(PacketData::ClockSnapshot(ClockSnapshot {
        clocks: vec![
            Clock {
                clock_id: Some(TRACE_CLOCK_ID),
                timestamp: Some(0),
                ..Default::default()
            },
            Clock {
                clock_id: Some(REALTIME_CLOCK_ID),
                timestamp: Some(start_timestamp_us.saturating_mul(1_000)),
                ..Default::default()
            },
        ],
        primary_trace_clock: Some(EnumOrUnknown::new(BuiltinClock::BUILTIN_CLOCK_REALTIME)),
        ..Default::default()
    }));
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
        ..Default::default()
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
        ..Default::default()
    })
    .collect();

    let interned_data = InternedData {
        event_categories: categories,
        debug_annotation_names: argument_names,
        ..Default::default()
    };
    let defaults = TracePacketDefaults {
        timestamp_clock_id: Some(TRACE_CLOCK_ID),
        ..Default::default()
    };

    TracePacket {
        interned_data: MessageField::some(interned_data),
        sequence_flags: Some(INCREMENTAL_STATE_CLEARED),
        trace_packet_defaults: MessageField::some(defaults),
        optional_trusted_packet_sequence_id: Some(SequenceId::TrustedPacketSequenceId(
            PACKET_SEQUENCE_ID,
        )),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{TracePacket, TraceStream};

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
