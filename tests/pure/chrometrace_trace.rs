use std::path::Path;

use perfetto_protos::chrome_trace_event::chrome_metadata;
use perfetto_protos::debug_annotation::{debug_annotation, DebugAnnotation};
use perfetto_protos::trace::Trace;
use perfetto_protos::trace_packet::{trace_packet, TracePacket};
use perfetto_protos::track_descriptor::TrackDescriptor;
use perfetto_protos::track_event::TrackEvent;
use protobuf::Message;

pub(crate) fn read_chrometrace_trace(path: impl AsRef<Path>) -> Trace {
    let path = path.as_ref();
    let mut file = std::fs::File::open(path)
        .unwrap_or_else(|error| panic!("open {}: {error}", path.display()));
    Trace::parse_from_reader(&mut file).unwrap_or_else(|error| {
        panic!("decode {} as Chrometrace protobuf: {error}", path.display())
    })
}

pub(crate) fn process_descriptor(trace: &Trace, pid: i32) -> Option<&TrackDescriptor> {
    track_descriptors(trace).find(|descriptor| {
        descriptor
            .process
            .as_ref()
            .is_some_and(|process| process.pid == Some(pid))
    })
}

pub(crate) fn thread_descriptor(trace: &Trace, pid: i32, tid: i32) -> Option<&TrackDescriptor> {
    track_descriptors(trace).find(|descriptor| {
        descriptor
            .thread
            .as_ref()
            .is_some_and(|thread| thread.pid == Some(pid) && thread.tid == Some(tid))
    })
}

pub(crate) fn thread_events(
    trace: &Trace,
    pid: i32,
    tid: i32,
) -> impl Iterator<Item = (&TracePacket, &TrackEvent)> {
    let track_uuid = thread_descriptor(trace, pid, tid).and_then(|descriptor| descriptor.uuid);
    track_events(trace).filter(move |(_, event)| event.track_uuid == track_uuid)
}

pub(crate) fn event_name<'a>(trace: &'a Trace, event: &TrackEvent) -> Option<&'a str> {
    let iid = event.has_name_iid().then(|| event.name_iid())?;
    trace
        .packet
        .iter()
        .filter_map(|packet| packet.interned_data.as_ref())
        .flat_map(|data| &data.event_names)
        .find(|name| name.iid == Some(iid))
        .and_then(|name| name.name.as_deref())
}

pub(crate) fn metadata_json<'a>(trace: &'a Trace, name: &str) -> Option<&'a str> {
    trace
        .packet
        .iter()
        .filter_map(|packet| match &packet.data {
            Some(trace_packet::Data::ChromeEvents(events)) => Some(events),
            _ => None,
        })
        .flat_map(|events| &events.metadata)
        .find(|metadata| metadata.name.as_deref() == Some(name))
        .and_then(|metadata| match metadata.value.as_ref()? {
            chrome_metadata::Value::JsonValue(value) => Some(value.as_str()),
            _ => None,
        })
}

pub(crate) fn event_category<'a>(trace: &'a Trace, event: &TrackEvent) -> Option<&'a str> {
    let iid = *event.category_iids.first()?;
    trace
        .packet
        .iter()
        .filter_map(|packet| packet.interned_data.as_ref())
        .flat_map(|data| &data.event_categories)
        .find(|category| category.iid == Some(iid))
        .and_then(|category| category.name.as_deref())
}

pub(crate) fn bool_annotation(trace: &Trace, event: &TrackEvent, name: &str) -> Option<bool> {
    match annotation(trace, event, name)?.value.as_ref()? {
        debug_annotation::Value::BoolValue(value) => Some(*value),
        _ => None,
    }
}

pub(crate) fn int_annotation(trace: &Trace, event: &TrackEvent, name: &str) -> Option<i64> {
    match annotation(trace, event, name)?.value.as_ref()? {
        debug_annotation::Value::IntValue(value) => Some(*value),
        _ => None,
    }
}

pub(crate) fn uint_annotation(trace: &Trace, event: &TrackEvent, name: &str) -> Option<u64> {
    match annotation(trace, event, name)?.value.as_ref()? {
        debug_annotation::Value::UintValue(value) => Some(*value),
        _ => None,
    }
}

pub(crate) fn string_annotation<'a>(
    trace: &'a Trace,
    event: &TrackEvent,
    name: &str,
) -> Option<&'a str> {
    let iid = match annotation(trace, event, name)?.value.as_ref()? {
        debug_annotation::Value::StringValueIid(iid) => *iid,
        _ => return None,
    };
    trace
        .packet
        .iter()
        .filter_map(|packet| packet.interned_data.as_ref())
        .flat_map(|data| &data.debug_annotation_string_values)
        .find(|value| value.iid == Some(iid))
        .and_then(|value| value.str.as_deref())
        .and_then(|value| std::str::from_utf8(value).ok())
}

fn track_descriptors(trace: &Trace) -> impl Iterator<Item = &TrackDescriptor> {
    trace.packet.iter().filter_map(|packet| match &packet.data {
        Some(trace_packet::Data::TrackDescriptor(descriptor)) => Some(descriptor),
        _ => None,
    })
}

fn track_events(trace: &Trace) -> impl Iterator<Item = (&TracePacket, &TrackEvent)> {
    trace.packet.iter().filter_map(|packet| match &packet.data {
        Some(trace_packet::Data::TrackEvent(event)) => Some((packet, event)),
        _ => None,
    })
}

fn annotation<'a>(trace: &Trace, event: &'a TrackEvent, name: &str) -> Option<&'a DebugAnnotation> {
    event.debug_annotations.iter().find(|annotation| {
        annotation.has_name_iid() && annotation_name(trace, annotation.name_iid()) == Some(name)
    })
}

fn annotation_name(trace: &Trace, iid: u64) -> Option<&str> {
    trace
        .packet
        .iter()
        .filter_map(|packet| packet.interned_data.as_ref())
        .flat_map(|data| &data.debug_annotation_names)
        .find(|value| value.iid == Some(iid))
        .and_then(|value| value.name.as_deref())
}
