//! Hand-written Perfetto protobuf messages for Chrometrace output.
//!
//! Only the messages (and the fields of those messages) that [`super::writer`]
//! actually sets are modeled here. Field numbers are taken from the upstream
//! `.proto` sources bundled with the `perfetto_protos` crate
//! (`perfetto_protos-0.51.1/protos/perfetto/...`):
//!   - `trace/trace_packet.proto` (`TracePacket`)
//!   - `trace/track_event/track_event.proto` (`TrackEvent`, `EventCategory`, `EventName`)
//!   - `trace/track_event/track_descriptor.proto` (`TrackDescriptor`)
//!   - `trace/track_event/process_descriptor.proto` (`ProcessDescriptor`)
//!   - `trace/track_event/thread_descriptor.proto` (`ThreadDescriptor`)
//!   - `trace/track_event/debug_annotation.proto` (`DebugAnnotation`, `DebugAnnotationName`)
//!   - `trace/interned_data/interned_data.proto` (`InternedData`)
//!   - `trace/profiling/profile_common.proto` (`InternedString`)
//!   - `trace/clock_snapshot.proto` (`ClockSnapshot`, `ClockSnapshot.Clock`)
//!   - `common/builtin_clock.proto` (`BuiltinClock`)
//!   - `trace/trace_packet_defaults.proto` (`TracePacketDefaults`)
//!   - `trace/chrome/chrome_trace_event.proto` (`ChromeEventBundle`, `ChromeMetadata`)
//!
//! Several upstream `oneof`s only ever have one variant set by the writer
//! (e.g. `TracePacket.optional_trusted_packet_sequence_id`,
//! `TrackDescriptor.static_or_dynamic_name`, `TrackEvent.name_field`,
//! `DebugAnnotation.name_field`, `ChromeMetadata.value`). Those are modeled as
//! plain `optional` fields on the tag the writer uses: the wire encoding of a
//! single-variant `oneof` is identical to an `optional` field with the same
//! field number, so this is a lossless simplification.
//!
//! Enum-typed fields (`TrackEvent.type`, `ClockSnapshot.primary_trace_clock`)
//! are modeled as plain `int32` fields with local constants, since protobuf
//! enums are wire-compatible with `int32`/varint.

use prost::Message;

/// `TrackEvent.type` (`trace/track_event/track_event.proto`).
pub(super) const TRACK_EVENT_TYPE_SLICE_BEGIN: i32 = 1;
pub(super) const TRACK_EVENT_TYPE_SLICE_END: i32 = 2;

/// `BuiltinClock` (`common/builtin_clock.proto`).
pub(super) const BUILTIN_CLOCK_REALTIME: i32 = 1;

#[derive(Clone, PartialEq, Message)]
pub(super) struct TracePacket {
    #[prost(uint64, optional, tag = "8")]
    pub(super) timestamp: Option<u64>,
    #[prost(uint32, optional, tag = "10")]
    pub(super) trusted_packet_sequence_id: Option<u32>,
    #[prost(message, optional, tag = "12")]
    pub(super) interned_data: Option<InternedData>,
    #[prost(uint32, optional, tag = "13")]
    pub(super) sequence_flags: Option<u32>,
    #[prost(message, optional, tag = "59")]
    pub(super) trace_packet_defaults: Option<TracePacketDefaults>,
    #[prost(oneof = "PacketData", tags = "5, 6, 11, 60")]
    pub(super) data: Option<PacketData>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub(super) enum PacketData {
    #[prost(message, tag = "5")]
    ChromeEvents(ChromeEventBundle),
    #[prost(message, tag = "6")]
    ClockSnapshot(ClockSnapshot),
    #[prost(message, tag = "11")]
    TrackEvent(TrackEvent),
    #[prost(message, tag = "60")]
    TrackDescriptor(TrackDescriptor),
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct ChromeEventBundle {
    #[prost(message, repeated, tag = "2")]
    pub(super) metadata: Vec<ChromeMetadata>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct ChromeMetadata {
    #[prost(string, optional, tag = "1")]
    pub(super) name: Option<String>,
    // Only the `json_value` (tag 5) variant of the `value` oneof is used.
    #[prost(string, optional, tag = "5")]
    pub(super) json_value: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct ClockSnapshot {
    #[prost(message, repeated, tag = "1")]
    pub(super) clocks: Vec<Clock>,
    #[prost(int32, optional, tag = "2")]
    pub(super) primary_trace_clock: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct Clock {
    #[prost(uint32, optional, tag = "1")]
    pub(super) clock_id: Option<u32>,
    #[prost(uint64, optional, tag = "2")]
    pub(super) timestamp: Option<u64>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct TracePacketDefaults {
    #[prost(uint32, optional, tag = "58")]
    pub(super) timestamp_clock_id: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct TrackDescriptor {
    #[prost(uint64, optional, tag = "1")]
    pub(super) uuid: Option<u64>,
    #[prost(uint64, optional, tag = "5")]
    pub(super) parent_uuid: Option<u64>,
    // Only the `name` (tag 2) variant of the `static_or_dynamic_name` oneof is
    // used.
    #[prost(string, optional, tag = "2")]
    pub(super) name: Option<String>,
    #[prost(message, optional, tag = "3")]
    pub(super) process: Option<ProcessDescriptor>,
    #[prost(message, optional, tag = "4")]
    pub(super) thread: Option<ThreadDescriptor>,
    #[prost(bool, optional, tag = "9")]
    pub(super) disallow_merging_with_system_tracks: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct ProcessDescriptor {
    #[prost(int32, optional, tag = "1")]
    pub(super) pid: Option<i32>,
    #[prost(string, optional, tag = "6")]
    pub(super) process_name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct ThreadDescriptor {
    #[prost(int32, optional, tag = "1")]
    pub(super) pid: Option<i32>,
    #[prost(int32, optional, tag = "2")]
    pub(super) tid: Option<i32>,
    #[prost(string, optional, tag = "5")]
    pub(super) thread_name: Option<String>,
    #[prost(int32, optional, tag = "3")]
    pub(super) legacy_sort_index: Option<i32>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct TrackEvent {
    #[prost(uint64, repeated, packed = "false", tag = "3")]
    pub(super) category_iids: Vec<u64>,
    // Only the `name_iid` (tag 10) variant of the `name_field` oneof is used.
    #[prost(uint64, optional, tag = "10")]
    pub(super) name_iid: Option<u64>,
    #[prost(int32, optional, tag = "9")]
    pub(super) type_: Option<i32>,
    #[prost(uint64, optional, tag = "11")]
    pub(super) track_uuid: Option<u64>,
    #[prost(message, repeated, tag = "4")]
    pub(super) debug_annotations: Vec<DebugAnnotation>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct DebugAnnotation {
    // Only the `name_iid` (tag 1) variant of the `name_field` oneof is used.
    #[prost(uint64, optional, tag = "1")]
    pub(super) name_iid: Option<u64>,
    #[prost(oneof = "AnnotationValue", tags = "2, 3, 4, 17")]
    pub(super) value: Option<AnnotationValue>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub(super) enum AnnotationValue {
    #[prost(bool, tag = "2")]
    BoolValue(bool),
    #[prost(uint64, tag = "3")]
    UintValue(u64),
    #[prost(int64, tag = "4")]
    IntValue(i64),
    #[prost(uint64, tag = "17")]
    StringValueIid(u64),
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct DebugAnnotationName {
    #[prost(uint64, optional, tag = "1")]
    pub(super) iid: Option<u64>,
    #[prost(string, optional, tag = "2")]
    pub(super) name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct InternedData {
    #[prost(message, repeated, tag = "1")]
    pub(super) event_categories: Vec<EventCategory>,
    #[prost(message, repeated, tag = "2")]
    pub(super) event_names: Vec<EventName>,
    #[prost(message, repeated, tag = "3")]
    pub(super) debug_annotation_names: Vec<DebugAnnotationName>,
    #[prost(message, repeated, tag = "29")]
    pub(super) debug_annotation_string_values: Vec<InternedString>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct EventCategory {
    #[prost(uint64, optional, tag = "1")]
    pub(super) iid: Option<u64>,
    #[prost(string, optional, tag = "2")]
    pub(super) name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct EventName {
    #[prost(uint64, optional, tag = "1")]
    pub(super) iid: Option<u64>,
    #[prost(string, optional, tag = "2")]
    pub(super) name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct InternedString {
    #[prost(uint64, optional, tag = "1")]
    pub(super) iid: Option<u64>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub(super) str: Option<Vec<u8>>,
}
