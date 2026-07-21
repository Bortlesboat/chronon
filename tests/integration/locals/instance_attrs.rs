use super::support::*;

const DEFAULT_MAX_OBJECT_ATTRS: usize = 10;
const ELLIPSIS: &str = "...";
const FIRST_FUNC: &str = "first_func";
const SECOND_FUNC: &str = "second_func";
const INSTANCE_ATTR_FRAMES: &[&str] = &[FIRST_FUNC, SECOND_FUNC];
const RENDER_POLICY_FRAMES: &[&str] = &[FIRST_FUNC];
const MODE_POLICY_CLASS: &str = "ModePolicy";
const MANY_ATTRS_CLASS: &str = "ManyAttrs";
const MANY_ATTR_PREFIX: &str = "a";
const MANY_ATTR_COUNT: usize = DEFAULT_MAX_OBJECT_ATTRS + 2;
const THE_CLASS_LOCAL: &str = "the_class";
const THE_MANY_ATTRS_LOCAL: &str = "the_many_attrs";

#[test]
fn test_instance_attrs_process() {
    assert_instance_attrs(run_script_and_get_locals_with_frames(
        &instance_attrs_script(),
        true,
        INSTANCE_ATTR_FRAMES,
    ));
}

#[test]
fn test_render_mode_policy_process() {
    assert_render_mode_policy_normal(run_script_and_get_locals_with_frames(
        &render_mode_policy_script(),
        true,
        RENDER_POLICY_FRAMES,
    ));
}

#[test]
fn test_render_mode_policy_verbose_process() {
    assert_render_mode_policy_verbose(run_script_and_get_locals_with_mode_and_frames(
        &render_mode_policy_script(),
        true,
        chronon::LocalRenderMode::Verbose,
        RENDER_POLICY_FRAMES,
    ));
}

#[test]
#[cfg(target_os = "linux")]
fn test_instance_attrs_core() {
    with_core_locals(
        &instance_attrs_script(),
        true,
        INSTANCE_ATTR_FRAMES,
        "instance attrs core test",
        assert_instance_attrs,
    );
}

#[test]
#[cfg(target_os = "linux")]
fn test_render_mode_policy_core() {
    with_core_locals(
        &render_mode_policy_script(),
        true,
        RENDER_POLICY_FRAMES,
        "render mode policy core test",
        assert_render_mode_policy_normal,
    );
}

#[test]
#[cfg(target_os = "linux")]
fn test_render_mode_policy_verbose_core() {
    with_core_locals_with_mode(
        &render_mode_policy_script(),
        true,
        chronon::LocalRenderMode::Verbose,
        RENDER_POLICY_FRAMES,
        "verbose render mode policy core test",
        assert_render_mode_policy_verbose,
    );
}

// A `__slots__` object with more slots than the normal cap: normal mode elides
// with a marker, verbose shows every slot. Guards the slot scanner honoring the
// render policy rather than a hardcoded MAX_SLOT_ATTRS.
const MANY_SLOTS_CLASS: &str = "ManySlots";
const MANY_SLOT_PREFIX: &str = "s";
const MANY_SLOT_COUNT: usize = 80;
const THE_MANY_SLOTS_LOCAL: &str = "the_many_slots";

#[test]
fn test_verbose_shows_all_slots_process() {
    // Render at unbounded width so the assertion sees the engine's full capture
    // rather than a terminal-width-clipped view.
    let threads = run_script_and_get_frame_data_with_mode_and_frames(
        &many_slots_script(),
        true,
        chronon::LocalRenderMode::Verbose,
        RENDER_POLICY_FRAMES,
    );
    let value = frame_binding_full(
        &threads,
        RENDER_POLICY_FRAMES,
        FIRST_FUNC,
        THE_MANY_SLOTS_LOCAL,
    );
    // Every slot present, no truncation marker.
    assert_object_attr_tokens_present(
        &value,
        MANY_SLOTS_CLASS,
        (0..MANY_SLOT_COUNT).map(slot_value),
    );
    assert_object_attr_marker_absent(&value, MANY_SLOTS_CLASS);
}

#[test]
fn test_normal_caps_slots_process() {
    let threads =
        run_script_and_get_locals_with_frames(&many_slots_script(), true, RENDER_POLICY_FRAMES);
    let first = frame_bindings(&threads, RENDER_POLICY_FRAMES, FIRST_FUNC);
    let value = local_value(first, THE_MANY_SLOTS_LOCAL);
    // Normal mode still elides an 80-slot object with a marker.
    assert_object_attr_marker_present(value, MANY_SLOTS_CLASS);
}

fn slot_value(idx: usize) -> String {
    format!("{MANY_SLOT_PREFIX}{idx}={idx}")
}

// A dict-backed instance attribute whose *name* exceeds the normal 96-char cap.
// Verbose reads the attribute name at the policy's (wide) name length instead of
// the old hardcoded 128-char cap, so a long attr name shows in full.
const LONG_ATTR_NAME_LEN: usize = 200;
const LONG_ATTR_CLASS: &str = "LongAttr";
const THE_LONG_ATTR_LOCAL: &str = "the_long_attr";

#[test]
fn test_verbose_shows_full_long_attribute_name_process() {
    let long_name = format!("a_{}", "x".repeat(LONG_ATTR_NAME_LEN - 2));
    let threads = run_script_and_get_frame_data_with_mode_and_frames(
        &long_attr_name_script(&long_name),
        true,
        chronon::LocalRenderMode::Verbose,
        RENDER_POLICY_FRAMES,
    );
    let value = frame_binding_full(
        &threads,
        RENDER_POLICY_FRAMES,
        FIRST_FUNC,
        THE_LONG_ATTR_LOCAL,
    );
    // The whole attribute name appears (as `name=1`), un-clipped.
    assert!(
        value.contains(&format!("{long_name}=1")),
        "expected full attr name in {value}"
    );
}

fn long_attr_name_script(long_name: &str) -> String {
    r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

class {long_attr_class}:
    def __init__(self):
        setattr(self, "{long_name}", 1)

long_attr_obj = {long_attr_class}()

def first_func():
    {the_long_attr_local} = long_attr_obj
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#
    .replace("{long_attr_class}", LONG_ATTR_CLASS)
    .replace("{long_name}", long_name)
    .replace("{the_long_attr_local}", THE_LONG_ATTR_LOCAL)
}

fn many_slots_script() -> String {
    r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

class {many_slots_class}:
    __slots__ = tuple(f"{many_slot_prefix}{i}" for i in range({many_slot_count}))
    def __init__(self):
        for i in range({many_slot_count}):
            setattr(self, f"{many_slot_prefix}{i}", i)

many_slots_obj = {many_slots_class}()

def first_func():
    {the_many_slots_local} = many_slots_obj
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#
    .replace("{many_slots_class}", MANY_SLOTS_CLASS)
    .replace("{many_slot_prefix}", MANY_SLOT_PREFIX)
    .replace("{many_slot_count}", &MANY_SLOT_COUNT.to_string())
    .replace("{the_many_slots_local}", THE_MANY_SLOTS_LOCAL)
}

fn instance_attrs_script() -> String {
    r#"
import pathlib

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

class Fictionary:
    def __init__(self, alpha, beta):
        self.alpha = alpha
        self.beta = beta

class KeySharing:
    def __init__(self, alpha, beta):
        self.alpha = alpha
        self.beta = beta

class SlottedBase:
    __slots__ = ("base_slot", "unset_base_slot")

    def __init__(self, base):
        self.base_slot = base

class SlottedChild(SlottedBase):
    __slots__ = ("child_slot", "unset_child_slot")

    def __init__(self, base, child):
        super().__init__(base)
        self.child_slot = child

class EmptySlotLeaf(SlottedChild):
    __slots__ = ()

class MixedSlots:
    __slots__ = ("slot_value", "__dict__")

    def __init__(self):
        self.slot_value = "slot"
        self.dynamic_value = "dict"

class PlainShadowSlotName(SlottedBase):
    base_slot = "class attribute does not hide the base data descriptor"

class DescriptorShadowSlotName(SlottedBase):
    @property
    def base_slot(self):
        return "descriptor"

    @base_slot.setter
    def base_slot(self, value):
        self.shadowed_base_slot = value

class Meta(type):
    pass

class CustomClass(metaclass=Meta):
    marker = "custom"

# Plain and materialized instance dictionaries.
inline_obj = Fictionary(1, "barbaridad")
materialized_obj = Fictionary(2, "baz")
materialized_obj.__dict__["gamma"] = [3, 4]
setattr(materialized_obj, "not an id", "strange")

# Split-key dictionaries.
split_obj_one = KeySharing(10, "ten")
split_obj_two = KeySharing(20, "twenty")

# Slot descriptors across the MRO, including mixed slots and __dict__.
slot_obj = EmptySlotLeaf("base", "child")
mixed_obj = MixedSlots()
mixed_obj.__dict__["slot_value"] = "shadowed"
plain_shadow_slot_obj = PlainShadowSlotName("plain-shadow-base")
descriptor_shadow_slot_obj = DescriptorShadowSlotName("descriptor-shadow-base")

# Path has slots, but should render through the scalar override printer.
path_obj = pathlib.Path("/tmp/chronon-slot-demo")
path_uncached_obj = pathlib.Path("/tmp/chronon-raw-path")
pure_windows_drive_obj = pathlib.PureWindowsPath("C:/tmp", "x")
pure_windows_rooted_obj = pathlib.PureWindowsPath("C:/tmp", "/reset")
pure_windows_unc_obj = pathlib.PureWindowsPath("//server/share", "file.txt")
force_cached_path_repr = str(path_obj)

def first_func():
    the_local = inline_obj
    the_class = Fictionary
    the_custom_class = CustomClass
    the_split_one = split_obj_one
    the_split_two = split_obj_two
    the_slot = slot_obj
    the_mixed = mixed_obj
    the_plain_shadow_slot = plain_shadow_slot_obj
    the_descriptor_shadow_slot = descriptor_shadow_slot_obj
    the_path = path_obj
    the_uncached_path = path_uncached_obj
    the_pure_windows_drive = pure_windows_drive_obj
    the_pure_windows_rooted = pure_windows_rooted_obj
    the_pure_windows_unc = pure_windows_unc_obj
    second_func(materialized_obj)

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#
    .to_string()
}

fn render_mode_policy_script() -> String {
    r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

class {mode_policy_class}:
    pass

class {many_attrs_class}:
    pass

many_attrs_obj = {many_attrs_class}()
for idx in range({many_attr_count}):
    setattr(many_attrs_obj, f"{many_attr_prefix}{idx}", idx)

def first_func():
    {the_class_local} = {mode_policy_class}
    {the_many_attrs_local} = many_attrs_obj
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#
    .replace("{mode_policy_class}", MODE_POLICY_CLASS)
    .replace("{many_attrs_class}", MANY_ATTRS_CLASS)
    .replace("{many_attr_count}", &MANY_ATTR_COUNT.to_string())
    .replace("{many_attr_prefix}", MANY_ATTR_PREFIX)
    .replace("{the_class_local}", THE_CLASS_LOCAL)
    .replace("{the_many_attrs_local}", THE_MANY_ATTRS_LOCAL)
}

fn assert_instance_attrs(threads: LocalsByThread) {
    let first = frame_bindings(&threads, INSTANCE_ATTR_FRAMES, FIRST_FUNC);
    let second = frame_bindings(&threads, INSTANCE_ATTR_FRAMES, SECOND_FUNC);

    assert_dict_backed_attrs(first, second);
    assert_split_dict_attrs(first);
    assert_slot_attrs(first);
    assert_class_attrs(first);
    assert_path_attrs(first);
}

fn assert_render_mode_policy_normal(threads: LocalsByThread) {
    let first = frame_bindings(&threads, RENDER_POLICY_FRAMES, FIRST_FUNC);
    let class_value = local_value(first, THE_CLASS_LOCAL);
    let many_attrs = local_value(first, THE_MANY_ATTRS_LOCAL);

    assert_contains(
        class_value,
        [object_open_token(MODE_POLICY_CLASS), ELLIPSIS.to_string()],
    );
    assert_not_contains(class_value, ["__module__", "__dict__", "__doc__"]);

    assert_object_attr_tokens_present(
        many_attrs,
        MANY_ATTRS_CLASS,
        (0..DEFAULT_MAX_OBJECT_ATTRS).map(attr_value),
    );
    // The omitted-attribute count is rendered as a `...(+N)` marker token; the
    // hint may overstate for generic objects, so assert on the marker shape
    // rather than an exact count.
    assert_object_attr_marker_present(many_attrs, MANY_ATTRS_CLASS);
    assert_object_attr_tokens_absent(
        many_attrs,
        MANY_ATTRS_CLASS,
        (DEFAULT_MAX_OBJECT_ATTRS..MANY_ATTR_COUNT).map(attr_value),
    );
}

fn assert_render_mode_policy_verbose(threads: LocalsByThread) {
    let first = frame_bindings(&threads, RENDER_POLICY_FRAMES, FIRST_FUNC);

    let class_value = local_value(first, THE_CLASS_LOCAL);
    let many_attrs = local_value(first, THE_MANY_ATTRS_LOCAL);

    assert_contains(
        class_value,
        [
            object_open_token(MODE_POLICY_CLASS),
            "__module__=\"__main__\"".to_string(),
        ],
    );
    assert_contains(many_attrs, [object_open_token(MANY_ATTRS_CLASS)]);
    assert_object_attr_tokens_present(
        many_attrs,
        MANY_ATTRS_CLASS,
        (DEFAULT_MAX_OBJECT_ATTRS..MANY_ATTR_COUNT).map(attr_value),
    );
    assert_object_attr_marker_absent(many_attrs, MANY_ATTRS_CLASS);
}

fn assert_dict_backed_attrs(first: &[BoundValue], second: &[BoundValue]) {
    let local = local_value(first, "the_local");
    let arg = local_value(second, "the_argument");

    assert_contains(local, ["Fictionary<", "alpha=1", "beta=\"barbaridad\""]);
    assert_contains(
        arg,
        [
            "Fictionary<",
            "alpha=2",
            "beta=\"baz\"",
            "gamma=[3, 4]",
            "[\"not an id\"]=\"strange\"",
        ],
    );
}

fn assert_split_dict_attrs(first: &[BoundValue]) {
    let split_one = local_value(first, "the_split_one");
    let split_two = local_value(first, "the_split_two");

    assert_contains(split_one, ["KeySharing<", "alpha=10", "beta=\"ten\""]);
    assert_contains(split_two, ["KeySharing<", "alpha=20", "beta=\"twenty\""]);
}

fn assert_slot_attrs(first: &[BoundValue]) {
    let slot = local_value(first, "the_slot");
    let mixed = local_value(first, "the_mixed");
    let plain_shadow = local_value(first, "the_plain_shadow_slot");
    let descriptor_shadow = local_value(first, "the_descriptor_shadow_slot");

    assert_contains(
        slot,
        [
            "EmptySlotLeaf<",
            "child_slot=\"child\"",
            "base_slot=\"base\"",
        ],
    );
    assert_not_contains(slot, ["unset_child_slot", "unset_base_slot"]);
    assert_contains(
        mixed,
        [
            "MixedSlots<",
            "slot_value=\"slot\"",
            "dynamic_value=\"dict\"",
        ],
    );
    assert_not_contains(mixed, ["slot_value=\"shadowed\""]);
    assert_contains(
        plain_shadow,
        ["PlainShadowSlotName<", "base_slot=\"plain-shadow-base\""],
    );
    assert_contains(
        descriptor_shadow,
        [
            "DescriptorShadowSlotName<",
            "shadowed_base_slot=\"descriptor-shadow-base\"",
        ],
    );
    assert_not_contains(descriptor_shadow, [", base_slot=", "<base_slot="]);
}

fn assert_class_attrs(first: &[BoundValue]) {
    let class_value = local_value(first, "the_class");
    let custom_class_value = local_value(first, "the_custom_class");

    assert_contains(class_value, ["Fictionary<", "..."]);
    assert_not_contains(class_value, ["__module__", "__dict__", "__doc__"]);
    assert!(
        custom_class_value.starts_with("CustomClass<"),
        "custom metaclass class local should use the class tp_name: {custom_class_value}"
    );
    assert_contains(custom_class_value, ["marker=\"custom\""]);
    assert_not_contains(custom_class_value, ["__module__", "__dict__", "__doc__"]);
}

fn assert_path_attrs(first: &[BoundValue]) {
    let path = local_value(first, "the_path");
    let uncached_path = local_value(first, "the_uncached_path");
    let pure_windows_drive = local_value(first, "the_pure_windows_drive");
    let pure_windows_rooted = local_value(first, "the_pure_windows_rooted");
    let pure_windows_unc = local_value(first, "the_pure_windows_unc");
    let expected_type = if cfg!(windows) {
        "WindowsPath"
    } else {
        "PosixPath"
    };

    assert_eq!(path, format!("{expected_type}('/tmp/chronon-slot-demo')"));
    assert_eq!(
        uncached_path,
        format!("{expected_type}('/tmp/chronon-raw-path')")
    );
    assert_eq!(pure_windows_drive, "PureWindowsPath('C:/tmp/x')");
    assert_eq!(pure_windows_rooted, "PureWindowsPath('C:/reset')");
    assert_eq!(
        pure_windows_unc,
        "PureWindowsPath('//server/share/file.txt')"
    );
    assert_not_contains(path, ["_raw_paths", "_str"]);
    assert_not_contains(uncached_path, ["_raw_paths", "_str"]);
    assert_not_contains(pure_windows_drive, ["_raw_paths", "_str"]);
    assert_not_contains(pure_windows_rooted, ["_raw_paths", "_str"]);
    assert_not_contains(pure_windows_unc, ["_raw_paths", "_str"]);
}

fn attr_value(idx: usize) -> String {
    format!("{MANY_ATTR_PREFIX}{idx}={idx}")
}

fn object_open_token(class_name: &str) -> String {
    format!("{class_name}<")
}

fn assert_object_attr_tokens_present<I, S>(value: &str, class_name: &str, expected: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let tokens = object_attr_tokens(value, class_name);
    for expected in expected {
        let expected = expected.as_ref();
        assert!(
            tokens.contains(&expected),
            "missing attr token {expected} in {value}"
        );
    }
}

fn assert_object_attr_tokens_absent<I, S>(value: &str, class_name: &str, unexpected: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let tokens = object_attr_tokens(value, class_name);
    for unexpected in unexpected {
        let unexpected = unexpected.as_ref();
        assert!(
            !tokens.contains(&unexpected),
            "unexpected attr token {unexpected} in {value}"
        );
    }
}

/// A truncated object ends with a `...(+N)` marker token reporting omitted
/// attributes (or a bare `...` when no count is available).
fn assert_object_attr_marker_present(value: &str, class_name: &str) {
    let tokens = object_attr_tokens(value, class_name);
    assert!(
        tokens
            .iter()
            .any(|t| t.starts_with("...(+") || *t == ELLIPSIS),
        "missing truncation marker token in {value}"
    );
}

/// A fully-rendered object carries no truncation marker at all.
fn assert_object_attr_marker_absent(value: &str, class_name: &str) {
    let tokens = object_attr_tokens(value, class_name);
    assert!(
        !tokens
            .iter()
            .any(|t| t.starts_with("...(+") || *t == ELLIPSIS),
        "unexpected truncation marker token in {value}"
    );
}

fn object_attr_tokens<'a>(value: &'a str, class_name: &str) -> Vec<&'a str> {
    let open = object_open_token(class_name);
    let body = value
        .strip_prefix(&open)
        .and_then(|value| value.strip_suffix('>'))
        .unwrap_or_else(|| panic!("expected {class_name}<...> object display, got {value}"));
    if body.is_empty() {
        Vec::new()
    } else {
        body.split(", ").collect()
    }
}
