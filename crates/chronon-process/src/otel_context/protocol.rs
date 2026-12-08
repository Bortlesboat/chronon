//! Published process schema and thread record layout.

use bytemuck::{bytes_of_mut, Zeroable};
use prost::Message as _;

use super::read;
use crate::{ProcessMemory, RemoteAddress, RemoteRead, TraceContext};

const SIGNATURE: [u8; 8] = *b"OTEL_CTX";
const VERSION: u32 = 2;
const MAX_PAYLOAD_LEN: u32 = 64 * 1024;

const SCHEMA_VERSION_KEY: &str = "threadlocal.schema_version";
/// The development name and the name the OTEP reserves for the stable schema.
const SCHEMA_VERSIONS: [&str; 2] = ["tlsdesc_v1_dev", "tls_v1"];

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Header {
    signature: [u8; 8],
    version: u32,
    payload_size: u32,
    /// Zero while the writer updates the payload.
    published_at: u64,
    payload: u64,
}

/// The fixed prefix of a thread context record.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
struct Record {
    trace_id: [u8; 16],
    span_id: [u8; 8],
    valid: u8,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(super) struct ProcessContext {
    #[prost(message, repeated, tag = "2")]
    attributes: Vec<KeyValue>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct KeyValue {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(message, optional, tag = "2")]
    value: Option<AnyValue>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct AnyValue {
    #[prost(string, optional, tag = "1")]
    string_value: Option<String>,
}

impl ProcessContext {
    pub(super) fn read<P: ProcessMemory>(memory: &P, address: u64) -> Option<Self> {
        let header: Header = read(memory, address)?;
        if header.signature != SIGNATURE
            || header.version != VERSION
            || header.published_at == 0
            || header.payload_size > MAX_PAYLOAD_LEN
        {
            return None;
        }
        let payload = memory
            .read_memory(
                RemoteAddress::new(header.payload as usize),
                header.payload_size as usize,
            )
            .ok()?;
        // A changed timestamp means the payload was replaced during the copy.
        let published_at: u64 = read(
            memory,
            address + std::mem::offset_of!(Header, published_at) as u64,
        )?;
        if published_at != header.published_at {
            return None;
        }
        Self::decode(payload.as_slice()).ok()
    }

    pub(super) fn has_thread_context_schema(&self) -> bool {
        self.attributes.iter().any(|attribute| {
            attribute.key == SCHEMA_VERSION_KEY
                && attribute
                    .value
                    .as_ref()
                    .and_then(|value| value.string_value.as_deref())
                    .is_some_and(|schema| SCHEMA_VERSIONS.contains(&schema))
        })
    }
}

pub(super) fn read_record<P: ProcessMemory>(memory: &P, variable: u64) -> Option<TraceContext> {
    let address = read::<u64>(memory, variable)?;
    if address == 0 {
        return None;
    }
    // A running thread can rewrite or replace its record. Read it twice,
    // with the pointer check between copies, in one remote call.
    let record_address = RemoteAddress::new(address as usize);
    let mut record = Record::zeroed();
    let mut current_address = 0_u64;
    let mut confirm = Record::zeroed();
    memory
        .read_vectored(&mut [
            RemoteRead::new(record_address, bytes_of_mut(&mut record)),
            RemoteRead::new(
                RemoteAddress::new(variable as usize),
                bytes_of_mut(&mut current_address),
            ),
            RemoteRead::new(record_address, bytes_of_mut(&mut confirm)),
        ])
        .ok()?;
    if record.valid != 1 || address != current_address || record != confirm {
        return None;
    }
    let Record {
        trace_id, span_id, ..
    } = record;
    (trace_id != [0; 16] && span_id != [0; 8]).then_some(TraceContext { trace_id, span_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own_process() -> crate::LinuxProcess {
        crate::LinuxProcess::new(std::process::id() as i32).unwrap()
    }

    fn address<T>(value: &T) -> u64 {
        std::ptr::from_ref(value) as u64
    }

    #[test]
    fn reads_published_schema() {
        let payload = ProcessContext {
            attributes: vec![KeyValue {
                key: SCHEMA_VERSION_KEY.to_string(),
                value: Some(AnyValue {
                    string_value: Some("tlsdesc_v1_dev".to_string()),
                }),
            }],
        }
        .encode_to_vec();
        let header = Header {
            signature: SIGNATURE,
            version: VERSION,
            payload_size: payload.len() as u32,
            published_at: 1,
            payload: payload.as_ptr() as u64,
        };

        let context = ProcessContext::read(&own_process(), address(&header)).unwrap();

        assert!(context.has_thread_context_schema());
    }
}
