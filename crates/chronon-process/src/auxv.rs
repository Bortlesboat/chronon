/// Iterates native-endian auxiliary vector pairs until `AT_NULL`.
///
/// The word size must be 4 or 8. A trailing partial pair is ignored.
pub(crate) struct AuxvEntries<'a> {
    entries: std::slice::ChunksExact<'a, u8>,
    word_size: usize,
    done: bool,
}

impl<'a> AuxvEntries<'a> {
    pub(crate) fn new(data: &'a [u8], word_size: usize) -> Option<Self> {
        if !matches!(word_size, 4 | 8) {
            return None;
        }
        Some(Self {
            entries: data.chunks_exact(word_size * 2),
            word_size,
            done: false,
        })
    }
}

impl Iterator for AuxvEntries<'_> {
    type Item = (u64, u64);

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let entry = self.entries.next()?;
        let (entry_type, value) = entry.split_at(self.word_size);
        let entry_type = parse_native_word(entry_type)?;
        if entry_type == libc::AT_NULL {
            self.done = true;
            return None;
        }
        Some((entry_type, parse_native_word(value)?))
    }
}

fn parse_native_word(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        4 => Some(u32::from_ne_bytes(bytes.try_into().ok()?) as u64),
        8 => Some(u64::from_ne_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}
