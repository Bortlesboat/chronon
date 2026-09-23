use std::path::Path;

use perfetto_protos::trace::Trace;
use perfetto_protos::trace_packet::trace_packet;
use perfetto_protos::track_event::track_event::Type;
use protobuf::Message;

/// Decode a Chrometrace protobuf test artifact.
pub fn read_chrometrace_trace(path: impl AsRef<Path>) -> std::io::Result<Trace> {
    let path = path.as_ref();
    let mut file = std::fs::File::open(path)?;
    Trace::parse_from_reader(&mut file).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("decode {} as Chrometrace protobuf: {error}", path.display()),
        )
    })
}

/// Check that a Chrometrace artifact contains at least one slice.
pub fn assert_chrometrace_trace(path: impl AsRef<Path>) -> std::io::Result<()> {
    let path = path.as_ref();
    let trace = read_chrometrace_trace(path)?;
    if trace.packet.iter().any(|packet| {
        matches!(
            &packet.data,
            Some(trace_packet::Data::TrackEvent(event))
                if event.type_() == Type::TYPE_SLICE_BEGIN
        )
    }) {
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "{} contains no slice-begin TrackEvent packets",
            path.display()
        ),
    ))
}
