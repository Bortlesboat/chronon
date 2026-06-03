use super::support::*;

#[test]
fn test_instance_attrs_process() {
    assert_instance_attrs(run_script_and_get_locals(&instance_attrs_script(), true));
}

#[test]
#[cfg(target_os = "linux")]
fn test_instance_attrs_core() {
    let Some(threads) = run_script_and_get_locals_for_core(&instance_attrs_script(), true) else {
        eprintln!("Skipping instance attrs core test: gcore unavailable");
        return;
    };
    assert_instance_attrs(threads);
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

fn assert_instance_attrs(threads: Vec<std::collections::HashMap<String, Vec<BoundValue>>>) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    assert_dict_backed_attrs(first, second);
    assert_split_dict_attrs(first);
    assert_slot_attrs(first);
    assert_class_attrs(first);
    assert_path_attrs(first);
}

fn assert_dict_backed_attrs(first: &[BoundValue], second: &[BoundValue]) {
    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");

    assert_contains(local, &["Fictionary<", "alpha=1", "beta=\"barbaridad\""]);
    assert_contains(
        arg,
        &[
            "Fictionary<",
            "alpha=2",
            "beta=\"baz\"",
            "gamma=[3, 4]",
            "[\"not an id\"]=\"strange\"",
        ],
    );
}

fn assert_split_dict_attrs(first: &[BoundValue]) {
    let split_one = binding_value(first, "the_split_one").expect("the_split_one missing");
    let split_two = binding_value(first, "the_split_two").expect("the_split_two missing");

    assert_contains(split_one, &["KeySharing<", "alpha=10", "beta=\"ten\""]);
    assert_contains(split_two, &["KeySharing<", "alpha=20", "beta=\"twenty\""]);
}

fn assert_slot_attrs(first: &[BoundValue]) {
    let slot = binding_value(first, "the_slot").expect("the_slot missing");
    let mixed = binding_value(first, "the_mixed").expect("the_mixed missing");
    let plain_shadow =
        binding_value(first, "the_plain_shadow_slot").expect("the_plain_shadow_slot missing");
    let descriptor_shadow = binding_value(first, "the_descriptor_shadow_slot")
        .expect("the_descriptor_shadow_slot missing");

    assert_contains(
        slot,
        &[
            "EmptySlotLeaf<",
            "child_slot=\"child\"",
            "base_slot=\"base\"",
        ],
    );
    assert_not_contains(slot, &["unset_child_slot", "unset_base_slot"]);
    assert_contains(
        mixed,
        &[
            "MixedSlots<",
            "slot_value=\"slot\"",
            "dynamic_value=\"dict\"",
        ],
    );
    assert_not_contains(mixed, &["slot_value=\"shadowed\""]);
    assert_contains(
        plain_shadow,
        &["PlainShadowSlotName<", "base_slot=\"plain-shadow-base\""],
    );
    assert_contains(
        descriptor_shadow,
        &[
            "DescriptorShadowSlotName<",
            "shadowed_base_slot=\"descriptor-shadow-base\"",
        ],
    );
    assert_not_contains(descriptor_shadow, &[", base_slot=", "<base_slot="]);
}

fn assert_class_attrs(first: &[BoundValue]) {
    let class_value = binding_value(first, "the_class").expect("the_class missing");
    let custom_class_value =
        binding_value(first, "the_custom_class").expect("the_custom_class missing");

    assert_contains(class_value, &["Fictionary<", "__module__=\"__main__\""]);
    assert!(
        custom_class_value.starts_with("CustomClass<"),
        "custom metaclass class local should use the class tp_name: {custom_class_value}"
    );
}

fn assert_path_attrs(first: &[BoundValue]) {
    let path = binding_value(first, "the_path").expect("the_path missing");
    let uncached_path =
        binding_value(first, "the_uncached_path").expect("the_uncached_path missing");
    let pure_windows_drive =
        binding_value(first, "the_pure_windows_drive").expect("the_pure_windows_drive missing");
    let pure_windows_rooted =
        binding_value(first, "the_pure_windows_rooted").expect("the_pure_windows_rooted missing");
    let pure_windows_unc =
        binding_value(first, "the_pure_windows_unc").expect("the_pure_windows_unc missing");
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
    assert_not_contains(path, &["_raw_paths", "_str"]);
    assert_not_contains(uncached_path, &["_raw_paths", "_str"]);
    assert_not_contains(pure_windows_drive, &["_raw_paths", "_str"]);
    assert_not_contains(pure_windows_rooted, &["_raw_paths", "_str"]);
    assert_not_contains(pure_windows_unc, &["_raw_paths", "_str"]);
}

fn assert_contains(value: &str, needles: &[&str]) {
    for needle in needles {
        assert!(value.contains(needle), "missing {needle} in {value}");
    }
}

fn assert_not_contains(value: &str, needles: &[&str]) {
    for needle in needles {
        assert!(!value.contains(needle), "unexpected {needle} in {value}");
    }
}
