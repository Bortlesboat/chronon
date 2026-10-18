//! Capture the raw IEEE-754 bits of `PyFloatObject.ob_fval` using debug offsets.

use crate::buffer::get_member_u64;
use crate::offsets::PyDebugOffsets;
use crate::preview::SimpleValue;
use chronon_process::{ProcessMemory, RemoteAddress};

pub(super) fn read_scalar<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> crate::Result<SimpleValue> {
    let size = offsets.float_object.size.as_usize();
    let off = offsets.float_object.ob_fval.as_usize();
    let read_len = size.max(off + std::mem::size_of::<f64>());
    let buf = handle.read_memory(addr, read_len)?;
    let bits = get_member_u64(&buf, off)?;
    Ok(SimpleValue::Float(bits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_process::StructOffset;
    use chronon_test_support::MockProcess;

    #[test]
    fn float_capture_preserves_negative_zero_and_nan_payload_bits() {
        let mock = MockProcess::new(1);
        let mut offsets = crate::offsets::test_offsets();
        offsets.float_object.ob_fval = StructOffset::new(16);
        for bits in [
            0x8000_0000_0000_0000u64,
            0x7ff0_0000_0000_0000,
            0x7ff8_1234_5678_9000,
        ] {
            let mut data = vec![0; offsets.float_object.size.as_usize().max(24)];
            data[16..24].copy_from_slice(&bits.to_ne_bytes());
            mock.set_memory(0x1000, &data);
            assert_eq!(
                read_scalar(&mock, &offsets, RemoteAddress::new(0x1000)).unwrap(),
                SimpleValue::Float(bits)
            );
        }
    }
}
