use chronon::TLBCIndex;

#[cfg(test)]
mod tlbc_index_tests {
    use super::*;

    #[test]
    fn test_tlbc_index_main_returns_zero() {
        // GIVEN
        // (no setup needed)

        // WHEN
        let index = TLBCIndex::main();

        // THEN
        assert_eq!(index.as_i32(), 0, "TLBCIndex::main() should return 0");
    }

    #[test]
    fn test_is_thread_local_positive_values() {
        // GIVEN
        let positive_values = [1, 2, 100, i32::MAX];

        for val in positive_values {
            // WHEN
            let is_thread_local = TLBCIndex::new(val).is_thread_local();

            // THEN
            assert!(is_thread_local, "Index {val} should be thread-local");
        }
    }

    #[test]
    fn test_is_thread_local_zero_and_negative_values() {
        // GIVEN
        let non_positive_values = [0, -1, -100, i32::MIN];

        for val in non_positive_values {
            // WHEN
            let is_thread_local = TLBCIndex::new(val).is_thread_local();

            // THEN
            assert!(!is_thread_local, "Index {val} should NOT be thread-local");
        }
    }

    #[test]
    fn test_is_main_zero_and_negative_values() {
        // GIVEN
        let non_positive_values = [0, -1, -100, i32::MIN];

        for val in non_positive_values {
            // WHEN
            let is_main = TLBCIndex::new(val).is_main();

            // THEN
            assert!(is_main, "Index {val} should be main");
        }
    }

    #[test]
    fn test_is_main_positive_values() {
        // GIVEN
        let positive_values = [1, 2, 100, i32::MAX];

        for val in positive_values {
            // WHEN
            let is_main = TLBCIndex::new(val).is_main();

            // THEN
            assert!(!is_main, "Index {val} should NOT be main");
        }
    }

    #[test]
    fn test_as_usize_positive_values() {
        // GIVEN
        let test_cases = [(0, 0), (1, 1), (100, 100), (i32::MAX, i32::MAX as usize)];

        for (val, expected) in test_cases {
            // WHEN
            let result = TLBCIndex::new(val).as_usize();

            // THEN
            assert_eq!(result, expected, "Index {val} should convert to {expected}");
        }
    }

    #[test]
    fn test_as_usize_negative_values_saturate_at_zero() {
        // GIVEN
        let negative_values = [-1, -100, i32::MIN];

        for val in negative_values {
            // WHEN
            let result = TLBCIndex::new(val).as_usize();

            // THEN
            assert_eq!(result, 0, "Index {val} should saturate to 0");
        }
    }

    #[test]
    fn test_display_main_index() {
        // GIVEN
        let main_values = [0, -1, -100];

        for val in main_values {
            // WHEN
            let display = format!("{}", TLBCIndex::new(val));

            // THEN
            assert_eq!(display, "main", "Index {val} should display as 'main'");
        }
    }

    #[test]
    fn test_display_thread_local_index() {
        // GIVEN
        let thread_local_values = [1, 2, 100];

        for val in thread_local_values {
            // WHEN
            let display = format!("{}", TLBCIndex::new(val));

            // THEN
            assert_eq!(display, format!("tlbc[{val}]"));
        }
    }

    #[test]
    fn test_main_helper_consistency() {
        // GIVEN
        let main_index = TLBCIndex::main();
        let zero_index = TLBCIndex::new(0);

        // WHEN
        let are_equal = main_index == zero_index;
        let as_i32 = main_index.as_i32();
        let is_main = main_index.is_main();
        let is_thread_local = main_index.is_thread_local();

        // THEN
        assert!(are_equal, "main() should equal new(0)");
        assert_eq!(as_i32, 0);
        assert!(is_main);
        assert!(!is_thread_local);
    }

    /// Test edge case: boundary between main and thread-local
    #[test]
    fn test_boundary_cases() {
        // GIVEN
        let zero = TLBCIndex::new(0);
        let one = TLBCIndex::new(1);
        let neg_one = TLBCIndex::new(-1);

        // WHEN (test index 0 - the boundary)
        let zero_is_main = zero.is_main();
        let zero_is_thread_local = zero.is_thread_local();
        let zero_as_usize = zero.as_usize();
        let zero_display = format!("{zero}");

        // THEN (index 0)
        assert!(zero_is_main);
        assert!(!zero_is_thread_local);
        assert_eq!(zero_as_usize, 0);
        assert_eq!(zero_display, "main");

        // WHEN (test index 1 - first thread-local)
        let one_is_main = one.is_main();
        let one_is_thread_local = one.is_thread_local();
        let one_as_usize = one.as_usize();
        let one_display = format!("{one}");

        // THEN (index 1)
        assert!(!one_is_main);
        assert!(one_is_thread_local);
        assert_eq!(one_as_usize, 1);
        assert_eq!(one_display, "tlbc[1]");

        // WHEN (test index -1 - also main)
        let neg_one_is_main = neg_one.is_main();
        let neg_one_is_thread_local = neg_one.is_thread_local();
        let neg_one_as_usize = neg_one.as_usize();
        let neg_one_display = format!("{neg_one}");

        // THEN (index -1)
        assert!(neg_one_is_main);
        assert!(!neg_one_is_thread_local);
        assert_eq!(neg_one_as_usize, 0); // saturates
        assert_eq!(neg_one_display, "main");
    }
}
