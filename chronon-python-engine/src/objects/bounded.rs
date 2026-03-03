//! Shared bounded-decoding helpers for string/bytes rendering.

const ELLIPSIS: &str = "...";

#[derive(Debug, Clone, Copy)]
pub(crate) struct DecodeBudget {
    pub read_len: usize,
    pub max_len: usize,
    pub truncated: bool,
}

impl DecodeBudget {
    #[must_use]
    pub(crate) fn from_total_len(total_len: usize, max_len: isize) -> Self {
        let max_len = max_len.max(0) as usize;

        if max_len == 0 {
            return Self {
                read_len: 0,
                max_len,
                truncated: false,
            };
        }

        if total_len <= max_len {
            return Self {
                read_len: total_len,
                max_len,
                truncated: false,
            };
        }

        if max_len <= ELLIPSIS.len() {
            return Self {
                read_len: 0,
                max_len,
                truncated: true,
            };
        }

        Self {
            read_len: max_len - ELLIPSIS.len(),
            max_len,
            truncated: true,
        }
    }

    #[must_use]
    pub(crate) const fn is_empty_output(self) -> bool {
        self.max_len == 0
    }

    #[must_use]
    pub(crate) const fn needs_ellipsis_only(self) -> bool {
        self.truncated && self.read_len == 0
    }

    #[must_use]
    pub(crate) fn finish_string(self, mut s: String) -> String {
        if !self.truncated {
            return s;
        }
        if self.max_len <= ELLIPSIS.len() {
            return ELLIPSIS[..self.max_len].to_string();
        }
        s.push_str(ELLIPSIS);
        s
    }

    #[must_use]
    pub(crate) fn ellipsis_bytes(self) -> Vec<u8> {
        ELLIPSIS.as_bytes()[..self.max_len.min(ELLIPSIS.len())].to_vec()
    }

    #[must_use]
    pub(crate) fn finish_bytes(self, mut b: Vec<u8>) -> Vec<u8> {
        if !self.truncated {
            return b;
        }
        if self.max_len <= ELLIPSIS.len() {
            return self.ellipsis_bytes();
        }
        b.extend_from_slice(ELLIPSIS.as_bytes());
        b
    }
}

#[cfg(test)]
mod tests {
    use super::DecodeBudget;

    #[test]
    fn budget_for_full_value() {
        let b = DecodeBudget::from_total_len(5, 5);
        assert_eq!(b.read_len, 5);
        assert!(!b.truncated);
    }

    #[test]
    fn budget_for_truncated_value() {
        let b = DecodeBudget::from_total_len(100, 10);
        assert_eq!(b.read_len, 7);
        assert!(b.truncated);
        assert_eq!(b.finish_string("abcdefg".to_string()), "abcdefg...");
    }

    #[test]
    fn budget_for_small_cap() {
        let b = DecodeBudget::from_total_len(100, 2);
        assert_eq!(b.read_len, 0);
        assert!(b.truncated);
        assert_eq!(b.finish_string(String::new()), "..");
        assert_eq!(b.ellipsis_bytes(), b"..".to_vec());
    }
}
