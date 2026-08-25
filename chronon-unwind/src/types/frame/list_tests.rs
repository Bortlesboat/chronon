use super::*;
use crate::native::{NativeFrameResolution, NativeSymbol, SourceLocation};
use chronon_python_engine::LocationInfo;

/// Helper to create a test `FrameInfo`.
fn make_frame(func: &str, file: &str, line: i32) -> FrameInfo {
    FrameInfo {
        file_name: file.into(),
        location: LocationInfo {
            lineno: line,
            end_lineno: line,
            column: 0,
            end_column: 0,
        },
        func_name: func.into(),
        opcode: None,
        entry_frame: Default::default(),
        basename_start: u32::try_from(chronon_process::basename_start(file)).unwrap_or(u32::MAX),
    }
}

#[test]
fn test_frame_list_from_cache() {
    let cached = Rc::new(vec![
        make_frame("cached1", "cache.py", 1),
        make_frame("cached2", "cache.py", 2),
    ]);
    let list = FrameList::from_cache(Rc::clone(&cached));

    // Should have length of cached vec
    assert_eq!(list.len(), 2);
    assert!(!list.is_empty());
}

#[test]
fn test_frame_list_chain() {
    let fresh_frames = vec![make_frame("fresh1", "new.py", 10)];
    let cached = Rc::new(vec![
        make_frame("cached1", "cache.py", 1),
        make_frame("cached2", "cache.py", 2),
        make_frame("cached3", "cache.py", 3),
    ]);

    let list = FrameList::chain(fresh_frames, Rc::clone(&cached), 1);

    // fresh (1) + cached[1..] (2) = 3
    assert_eq!(list.len(), 3);
}

#[test]
fn test_frame_list_len_chain() {
    let fresh = vec![make_frame("fresh", "new.py", 1)];
    let cached = Rc::new(vec![
        make_frame("cached1", "cache.py", 1),
        make_frame("cached2", "cache.py", 2),
    ]);

    let list = FrameList::chain(fresh, cached, 0);
    // 1 fresh + 2 cached = 3
    assert_eq!(list.len(), 3);
}

#[test]
fn test_frame_list_len_chain_with_offset() {
    let fresh = vec![make_frame("fresh", "new.py", 1)];
    let cached = Rc::new(vec![
        make_frame("cached1", "cache.py", 1),
        make_frame("cached2", "cache.py", 2),
        make_frame("cached3", "cache.py", 3),
        make_frame("cached4", "cache.py", 4),
    ]);

    // Start from index 2, so only cached3 and cached4 are included
    let list = FrameList::chain(fresh, cached, 2);
    // 1 fresh + 2 cached = 3
    assert_eq!(list.len(), 3);
}

#[test]
fn test_frame_list_iter_owned() {
    let list = FrameList::owned(vec![
        make_frame("first", "test.py", 1),
        make_frame("second", "test.py", 2),
        make_frame("third", "test.py", 3),
    ]);

    let names: Vec<&str> = list.iter().map(|f| f.func_name.as_ref()).collect();
    assert_eq!(names, vec!["first", "second", "third"]);
}

#[test]
fn test_frame_list_iter_chain() {
    let fresh = vec![
        make_frame("fresh1", "new.py", 1),
        make_frame("fresh2", "new.py", 2),
    ];
    let cached = Rc::new(vec![
        make_frame("cached1", "cache.py", 10),
        make_frame("cached2", "cache.py", 20),
    ]);

    let list = FrameList::chain(fresh, cached, 0);

    // Chain iterator yields fresh first, then cached
    let names: Vec<&str> = list.iter().map(|f| f.func_name.as_ref()).collect();
    assert_eq!(names, vec!["fresh1", "fresh2", "cached1", "cached2"]);
}

#[test]
fn test_frame_list_iter_size_hint() {
    let fresh = vec![make_frame("f1", "new.py", 1)];
    let cached = Rc::new(vec![
        make_frame("c1", "cache.py", 1),
        make_frame("c2", "cache.py", 2),
    ]);

    let list = FrameList::chain(fresh, cached, 0);
    let iter = list.iter();

    let (lo, hi) = iter.size_hint();
    assert_eq!(lo, 3);
    assert_eq!(hi, Some(3));
}

#[test]
fn test_frame_list_iter_double_ended() {
    let fresh = vec![make_frame("fresh", "new.py", 1)];
    let cached = Rc::new(vec![
        make_frame("cached1", "cache.py", 10),
        make_frame("cached2", "cache.py", 20),
    ]);

    let list = FrameList::chain(fresh, cached, 0);
    let mut iter = list.iter();

    // next_back should yield from cached first (in reverse)
    assert_eq!(iter.next_back().unwrap().func_name.as_ref(), "cached2");
    assert_eq!(iter.next_back().unwrap().func_name.as_ref(), "cached1");
    assert_eq!(iter.next_back().unwrap().func_name.as_ref(), "fresh");
    assert!(iter.next_back().is_none());
}

#[test]
fn test_frame_list_into_vec_owned() {
    let frames = vec![make_frame("a", "test.py", 1), make_frame("b", "test.py", 2)];
    let list = FrameList::owned(frames);

    let result = list.into_vec();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].func_name.as_ref(), "a");
    assert_eq!(result[1].func_name.as_ref(), "b");
}

#[test]
fn test_frame_list_into_vec_chain() {
    let fresh = vec![make_frame("fresh", "new.py", 1)];
    let cached = Rc::new(vec![
        make_frame("cached1", "cache.py", 10),
        make_frame("cached2", "cache.py", 20),
    ]);

    let list = FrameList::chain(fresh, cached, 0);
    let result = list.into_vec();

    assert_eq!(result.len(), 3);
    assert_eq!(result[0].func_name.as_ref(), "fresh");
    assert_eq!(result[1].func_name.as_ref(), "cached1");
    assert_eq!(result[2].func_name.as_ref(), "cached2");
}

#[test]
fn test_frame_list_iter_all_flamegraph_order_owned() {
    let list = FrameList::owned(vec![
        make_frame("top", "test.py", 1),
        make_frame("bottom", "test.py", 2),
    ]);

    let refs: Vec<_> = list.iter_all_flamegraph_order().collect();
    assert_eq!(refs.len(), 2);

    // All should be Python frames
    assert!(matches!(refs[0], FrameRef::Python(_)));
    assert!(matches!(refs[1], FrameRef::Python(_)));

    // Check names in flamegraph order
    assert_eq!(refs[0].display_name(), "bottom");
    assert_eq!(refs[1].display_name(), "top");
}

#[test]
fn leaf_frame_extends_owned_stack_without_changing_original() {
    // GIVEN
    let list = FrameList::owned(vec![
        make_frame("top", "test.py", 1),
        make_frame("bottom", "test.py", 2),
    ]);

    // WHEN
    let extended = list.with_leaf_frame(FrameInfo::synthetic("syscall: read(/tmp/input)"));

    // THEN
    assert_eq!(
        list.iter_all()
            .map(|frame| frame.func_name())
            .collect::<Vec<_>>(),
        ["top", "bottom"]
    );
    assert_eq!(
        extended
            .iter_all()
            .map(|frame| frame.func_name())
            .collect::<Vec<_>>(),
        ["syscall: read(/tmp/input)", "top", "bottom"]
    );
    assert_eq!(
        extended
            .iter_all_flamegraph_order()
            .map(|frame| frame.func_name())
            .collect::<Vec<_>>(),
        ["bottom", "top", "syscall: read(/tmp/input)"]
    );
}

#[test]
fn leaf_frame_does_not_copy_or_pollute_shared_cache_tail() {
    // GIVEN
    let cached = Rc::new(vec![make_frame("cached", "test.py", 1)]);
    let list = FrameList::chain(Vec::new(), Rc::clone(&cached), 0);

    // WHEN
    let extended = list.with_leaf_frame(FrameInfo::synthetic("syscall:futex"));

    // THEN
    assert!(Rc::ptr_eq(
        &cached,
        match &extended.inner {
            FrameListInner::Cached { tail, .. } => tail,
            _ => panic!("expected cached frame list"),
        }
    ));
    assert_eq!(cached.len(), 1);
    assert_eq!(list.len(), 1);
    assert_eq!(extended.len(), 2);
    assert_eq!(
        extended
            .iter_all_flamegraph_order()
            .map(|frame| frame.func_name())
            .collect::<Vec<_>>(),
        ["cached", "syscall:futex"]
    );
}

#[test]
fn leaf_frame_preserves_hybrid_native_frames() {
    // GIVEN
    let native = NativeFrame {
        pc: 0x1234,
        resolution: NativeFrameResolution::Unknown,
        is_python_runtime: false,
        kind: crate::native::NativeFrameKind::Native,
    };
    let list = FrameList::from_hybrid(vec![
        HybridFrame::Python(make_frame("python", "test.py", 1)),
        HybridFrame::Native(native.clone()),
    ]);

    // WHEN
    let extended = list.with_leaf_frame(FrameInfo::synthetic("syscall: read(/tmp/input)"));
    let frames: Vec<_> = extended.iter_all().collect();

    // THEN
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].func_name(), "syscall: read(/tmp/input)");
    assert!(matches!(frames[1], FrameRef::Python(_)));
    assert!(frames[2].is_native());
    assert_eq!(
        extended
            .iter_all_flamegraph_order()
            .last()
            .map(|frame| frame.func_name()),
        Some("syscall: read(/tmp/input)")
    );

    let native_only = FrameList::from_native(vec![native]);
    assert_eq!(native_only.len(), 1);
    assert!(native_only.iter().next().is_none());
    assert!(native_only.iter_all().all(|frame| frame.is_native()));

    let extended = native_only.with_leaf_frame(FrameInfo::synthetic("syscall: read"));
    assert_eq!(
        extended
            .iter_all()
            .map(|frame| frame.func_name())
            .collect::<Vec<_>>(),
        ["syscall: read", "<unknown>"]
    );
}

#[test]
fn test_frame_list_all_iter_size_hint_for_chain() {
    let fresh = vec![make_frame("fresh", "new.py", 1)];
    let cached = Rc::new(vec![
        make_frame("cached_bottom", "cache.py", 10),
        make_frame("cached_middle", "cache.py", 20),
    ]);
    let list = FrameList::chain(fresh, cached, 0);

    assert_eq!(list.iter_all_flamegraph_order().size_hint(), (3, Some(3)));
    assert_eq!(list.iter_all().size_hint(), (3, Some(3)));
    assert_eq!(
        list.iter_all_flamegraph_order()
            .map(|frame| frame.display_name().into_owned())
            .collect::<Vec<_>>(),
        ["cached_middle", "cached_bottom", "fresh"]
    );
}

#[test]
fn test_python_frame_ref_methods() {
    let frame = make_frame("test_func", "test.py", 42);
    let py_ref = FrameRef::Python(&frame);

    assert!(!py_ref.is_native());
    assert_eq!(py_ref.display_name(), "test_func");
    assert_eq!(py_ref.module_or_unknown(), "<unknown>");
    assert!(py_ref.as_python().is_some());
}

#[test]
fn test_symbolized_native_frame_ref_methods() {
    let frame = NativeFrame {
        pc: 0x1234,
        resolution: NativeFrameResolution::Symbol(
            NativeSymbol::new(
                "native_func",
                SourceLocation {
                    file: Some("src/native.rs".into()),
                    line: Some(27),
                    ..Default::default()
                },
                "libnative.so",
                0x10,
            )
            .into(),
        ),
        is_python_runtime: false,
        kind: Default::default(),
    };
    let native_ref = FrameRef::Native(&frame);

    assert_eq!(native_ref.display_name(), "native_func");
    assert_eq!(native_ref.module_or_unknown(), "libnative.so");
    assert!(native_ref.as_python().is_none());
}

#[test]
fn test_unsymbolized_native_frame_ref_fallbacks() {
    let frame = NativeFrame {
        pc: 0x1234,
        resolution: NativeFrameResolution::Unknown,
        is_python_runtime: false,
        kind: Default::default(),
    };
    let native_ref = FrameRef::Native(&frame);

    assert_eq!(native_ref.display_name(), "<0x1234>");
    assert_eq!(native_ref.module_or_unknown(), "<unknown>");
}
