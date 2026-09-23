#![cfg(target_os = "linux")]
//! Live-process module discovery tests for Linux.

use chronon_native_engine::{ModuleManager, ModuleSource};

#[test]
fn refresh_discovers_the_running_test_image() {
    let pid = i32::try_from(std::process::id()).expect("test PID fits i32");
    let probe_addr = refresh_discovers_the_running_test_image as *const () as usize as u64;
    let process = chronon_process::LinuxProcess::without_liveness_check(pid);
    let mut manager = ModuleManager::new(process, None);

    let changed = manager.refresh().expect("refresh live process modules");

    assert_eq!(manager.generation(), 1);
    assert!(
        !changed.is_empty(),
        "initial refresh must discover mapped files"
    );
    assert!(
        manager.find_module(probe_addr).is_some(),
        "refreshed modules must contain the running test image"
    );
}
