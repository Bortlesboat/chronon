use std::path::Path;

use perfetto_protos::trace::Trace;
use perfetto_protos::trace_packet::trace_packet;
use perfetto_protos::track_event::track_event::Type;
use protobuf::Message;

pub(crate) fn read_chrometrace_trace(path: impl AsRef<Path>) -> Trace {
    let path = path.as_ref();
    let mut file = std::fs::File::open(path)
        .unwrap_or_else(|error| panic!("open {}: {error}", path.display()));
    Trace::parse_from_reader(&mut file).unwrap_or_else(|error| {
        panic!("decode {} as Chrometrace protobuf: {error}", path.display())
    })
}

#[allow(dead_code)]
pub(crate) fn assert_chrometrace_trace(path: impl AsRef<Path>) {
    let path = path.as_ref();
    let trace = read_chrometrace_trace(path);

    assert!(
        trace.packet.iter().any(|packet| matches!(
            &packet.data,
            Some(trace_packet::Data::TrackEvent(event))
                if event.type_() == Type::TYPE_SLICE_BEGIN
        )),
        "{} contains no slice-begin TrackEvent packets",
        path.display()
    );
}
