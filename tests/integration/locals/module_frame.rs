use super::support::*;

const MODULE_FRAME_SCRIPT: &str = r#"
module_marker = "chronon_module_marker"
module_payload = {"module_key": 42}

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b"ready")
time.sleep(10_000)
"#;

const CLASS_BODY_SCRIPT: &str = r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

class ClassBodyFrame:
    class_marker = "chronon_class_marker"

    def method(self):
        return __class__

    sock.sendall(b"ready")
    time.sleep(10_000)
"#;

#[test]
fn test_module_frame_globals_process() {
    let threads =
        run_script_and_get_frame_data_with_frames(MODULE_FRAME_SCRIPT, true, &["<module>"]);
    assert_module_globals(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_module_frame_globals_core() {
    with_core_frame_data(
        MODULE_FRAME_SCRIPT,
        true,
        &["<module>"],
        "module frame globals core test",
        assert_module_globals,
    );
}

#[test]
fn test_class_body_mapping_locals_process() {
    let threads =
        run_script_and_get_frame_data_with_frames(CLASS_BODY_SCRIPT, true, &["ClassBodyFrame"]);
    assert_class_body_locals(threads);
}

#[test]
#[cfg(target_os = "linux")]
fn test_class_body_mapping_locals_core() {
    with_core_frame_data(
        CLASS_BODY_SCRIPT,
        true,
        &["ClassBodyFrame"],
        "class body mapping locals core test",
        assert_class_body_locals,
    );
}

fn assert_module_globals(threads: LocalFrameDataByThread) {
    let module = frame_data(&threads, &["<module>"], "<module>");

    assert!(
        module.is_globals_namespace(),
        "module frame should be labeled as globals: {module:?}"
    );
    assert_eq!(
        local_value(module, "module_marker"),
        "\"chronon_module_marker\""
    );
    assert_contains(
        &local_value(module, "module_payload"),
        ["\"module_key\"", "42"],
    );
    assert!(
        binding_value(module, "__builtins__").is_none(),
        "normal module globals should hide dunder boilerplate: {module:?}"
    );
}

fn assert_class_body_locals(threads: LocalFrameDataByThread) {
    let class_body = frame_data(&threads, &["ClassBodyFrame"], "ClassBodyFrame");

    assert!(
        !class_body.is_globals_namespace(),
        "class body frame should be labeled as locals: {class_body:?}"
    );
    assert_eq!(
        local_value(class_body, "class_marker"),
        "\"chronon_class_marker\""
    );
    assert!(
        binding_value(class_body, "__classcell__").is_none(),
        "normal class locals should hide dunder boilerplate: {class_body:?}"
    );
}

fn binding_value(frame: &chronon_unwind::FrameLocals, name: &str) -> Option<String> {
    frame
        .variables()
        .iter()
        .find(|binding| binding.name().value.equals_str(name))
        .map(|binding| {
            super::support::render_plain(binding.value(), super::support::TEST_RENDER_WIDTH)
        })
}

fn local_value(frame: &chronon_unwind::FrameLocals, name: &str) -> String {
    binding_value(frame, name).unwrap_or_else(|| panic!("{name} missing"))
}
