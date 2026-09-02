#[cfg(test)]
use super::frame_key::*;
use super::output_fs::*;
use super::thread_key::*;

#[cfg(test)]
use rustc_hash::FxBuildHasher;
#[cfg(test)]
use std::hash::BuildHasher;
use std::io::{self, Write as IoWrite};
#[cfg(test)]
use std::rc::Rc;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn temporary_files(parent: &Path, suffix: &str) -> Vec<PathBuf> {
        // Reserved temp names are `.{suffix}.{pid}.{id}`, independent of the
        // destination basename.
        let prefix = format!(".{suffix}.");
        parent
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
            })
            .collect()
    }

    #[test]
    fn write_atomic_removes_temporary_file_after_write_error() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");

        let error = write_atomic(&destination, "final.tmp", 16, |writer| {
            writer.write_all(b"partial")?;
            Err(io::Error::other("injected write failure"))
        })
        .unwrap_err();

        assert_eq!(error.to_string(), "injected write failure");
        assert!(temporary_files(parent.path(), "final.tmp").is_empty());
        assert!(!destination.exists());
    }

    #[test]
    fn write_atomic_removes_temporary_file_after_rename_error() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");
        std::fs::create_dir(&destination).unwrap();

        write_atomic(&destination, "final.tmp", 16, |writer| {
            writer.write_all(b"complete")
        })
        .unwrap_err();

        assert!(temporary_files(parent.path(), "final.tmp").is_empty());
        assert!(destination.is_dir());
    }

    #[test]
    fn write_atomic_keeps_destination_and_removes_temporary_file_on_success() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");

        write_atomic(&destination, "final.tmp", 16, |writer| {
            writer.write_all(b"complete")
        })
        .unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"complete");
        assert!(temporary_files(parent.path(), "final.tmp").is_empty());
    }

    #[test]
    fn temporary_file_guard_persist_renames_and_disarms() {
        let parent = tempfile::tempdir().unwrap();
        let temporary = parent.path().join("scratch.tmp");
        let destination = parent.path().join("final");
        std::fs::write(&temporary, b"payload").unwrap();

        let guard = TemporaryFileGuard::new(temporary.clone(), destination.clone());
        guard.persist().unwrap();

        assert!(!temporary.exists());
        assert_eq!(std::fs::read(&destination).unwrap(), b"payload");
    }

    #[test]
    fn temporary_file_guard_removes_temporary_on_drop() {
        let parent = tempfile::tempdir().unwrap();
        let temporary = parent.path().join("scratch.tmp");
        let destination = parent.path().join("final");
        std::fs::write(&temporary, b"payload").unwrap();

        drop(TemporaryFileGuard::new(temporary.clone(), destination));

        assert!(!temporary.exists());
    }

    #[test]
    fn temporary_file_guard_failed_persist_keeps_temporary_armed() {
        let parent = tempfile::tempdir().unwrap();
        let temporary = parent.path().join("scratch.tmp");
        std::fs::write(&temporary, b"payload").unwrap();
        // A pre-existing directory at the destination makes the rename fail.
        let destination = parent.path().join("final");
        std::fs::create_dir(&destination).unwrap();

        let guard = TemporaryFileGuard::new(temporary.clone(), destination.clone());
        // `persist` consumes the guard; on the failed rename it drops still
        // armed, removing the temporary and leaving the destination untouched.
        assert!(guard.persist().is_err());

        assert!(!temporary.exists());
        assert!(destination.is_dir());
    }

    #[test]
    fn create_file_reserves_a_temporary_beside_the_destination() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");

        let (guard, _file) = TemporaryFileGuard::create_file(&destination, "final.tmp").unwrap();

        // Reserved in the destination's own directory, under a short name that
        // does not embed the destination basename.
        assert_eq!(guard.path().parent(), Some(parent.path()));
        let name = guard.path().file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".final.tmp."), "{name}");
        assert!(!name.contains("profile.json"), "{name}");
        assert!(guard.path().exists());
    }

    #[test]
    fn create_file_tolerates_a_destination_basename_near_name_max() {
        let parent = tempfile::tempdir().unwrap();
        // A valid destination basename right up against NAME_MAX (255 on Linux).
        // Appending the temp suffix onto this basename would overflow it; the
        // parent-anchored short name must not.
        let destination = parent.path().join("z".repeat(255));

        let (guard, _file) =
            TemporaryFileGuard::create_file(&destination, "chronon.tmp").expect("reserve temp");
        assert!(guard.path().exists());
        guard.persist().unwrap();
        assert!(destination.exists());
    }

    #[cfg(unix)]
    #[test]
    fn persist_carries_the_previous_destination_mode() {
        use std::os::unix::fs::PermissionsExt;

        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.bin");
        // A pre-existing 0600 file at the destination.
        std::fs::write(&destination, b"old").unwrap();
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o600)).unwrap();

        let (guard, mut file) = TemporaryFileGuard::create_file(&destination, "final.tmp").unwrap();
        file.write_all(b"new").unwrap();
        drop(file);
        guard.persist().unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        let mode = std::fs::metadata(&destination)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "existing mode must be carried over");
    }

    #[test]
    fn concurrent_atomic_writes_own_separate_temporary_files() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("profile.json");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

        let handles: Vec<_> = [b"first".as_slice(), b"second".as_slice()]
            .into_iter()
            .map(|content| {
                let destination = destination.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    write_atomic(&destination, "final.tmp", 16, |writer| {
                        writer.write_all(content)?;
                        barrier.wait();
                        Ok(())
                    })
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();

        assert!(results.iter().any(Result::is_ok));
        assert!(matches!(
            std::fs::read(&destination).unwrap().as_slice(),
            b"first" | b"second"
        ));
        assert!(temporary_files(parent.path(), "final.tmp").is_empty());
    }

    #[test]
    fn thread_key_preserves_ids() {
        // Normal positive values
        let key = ThreadKey::new(100, 200);
        assert_eq!(key.0 >> 64, 100);
        assert_eq!(key.tid(), 200);
    }

    #[test]
    fn thread_key_accepts_zero_ids() {
        let key = ThreadKey::new(0, 0);
        assert_eq!(key.0, 0);
    }

    #[test]
    fn thread_key_distinguishes_id_pairs() {
        // Different (pid, tid) pairs must produce different keys
        let k1 = ThreadKey::new(1, 2);
        let k2 = ThreadKey::new(2, 1);
        assert_ne!(k1, k2);

        // Same tid, different pid
        let k3 = ThreadKey::new(100, 1);
        let k4 = ThreadKey::new(200, 1);
        assert_ne!(k3, k4);
    }

    #[test]
    fn thread_key_preserves_negative_process_id_bits() {
        // Negative pid wraps via u32 cast (should not sign-extend)
        let key = ThreadKey::new(-1, 1);
        assert_eq!(key.process_id(), u32::MAX);
        assert_eq!(key.tid(), 1);
    }

    #[test]
    fn thread_key_preserves_wire_process_id() {
        let key = ThreadKey::from_wire(u32::MAX, 1);
        assert_eq!(key.process_id(), u32::MAX);
    }

    #[test]
    fn thread_key_preserves_full_64_bit_thread_id() {
        let thread_id = 0x1_0000_0001;
        let key = ThreadKey::new(123, thread_id);
        assert_eq!(key.0 >> 64, 123);
        assert_eq!(key.tid(), thread_id);
    }

    #[test]
    fn intern_frame_returns_cached_idx_on_repeat_lookup() {
        let func: Rc<str> = Rc::from("worker");
        let file: Rc<str> = Rc::from("app.py");
        let mut table = FrameKeyTable::new();
        let mut cache = StringHashCache::default();
        let mut next: u32 = 0;
        let key = FrameKeyRef::Python {
            func: InternedString::from_rc(&func),
            file: InternedString::from_rc(&file),
            line: 1,
            col: 0,
        };
        let a = intern_frame(&mut table, &mut cache, &key, || {
            let i = next;
            next += 1;
            i
        });
        let b = intern_frame(&mut table, &mut cache, &key, || {
            let i = next;
            next += 1;
            i
        });
        assert_eq!(a, 0);
        assert_eq!(b, 0);
        assert_eq!(next, 1, "build must run exactly once");
    }

    #[test]
    fn unresolved_module_offsets_share_one_frame_key() {
        let first_module: Rc<str> = Rc::from("libfixture.so");
        let second_module: Rc<str> = Rc::from("libfixture.so");
        let mut table = FrameKeyTable::new();
        let mut cache = StringHashCache::default();
        let mut next = 0;

        let mut intern = |module: &Rc<str>| {
            intern_frame(
                &mut table,
                &mut cache,
                &FrameKeyRef::NativeUnresolved(
                    chronon_process::UnresolvedFrameIdentity::ModuleOffset {
                        module: InternedString::from_rc(module),
                        offset: 0x234,
                    },
                ),
                || {
                    let idx = next;
                    next += 1;
                    idx
                },
            )
        };

        assert_eq!(intern(&first_module), intern(&second_module));
        assert_eq!(next, 1);
    }

    #[test]
    fn intern_frame_dedupes_distinct_rcs_with_equal_contents() {
        let func1: Rc<str> = Rc::from("worker");
        let file1: Rc<str> = Rc::from("app.py");
        let func2: Rc<str> = Rc::from("worker");
        let file2: Rc<str> = Rc::from("app.py");
        assert!(!Rc::ptr_eq(&func1, &func2));

        let mut table = FrameKeyTable::new();
        let mut cache = StringHashCache::default();
        let mut next: u32 = 0;
        let bump = |next: &mut u32| {
            let i = *next;
            *next += 1;
            i
        };

        let a = intern_frame(
            &mut table,
            &mut cache,
            &FrameKeyRef::Python {
                func: InternedString::from_rc(&func1),
                file: InternedString::from_rc(&file1),
                line: 7,
                col: 0,
            },
            || bump(&mut next),
        );
        let b = intern_frame(
            &mut table,
            &mut cache,
            &FrameKeyRef::Python {
                func: InternedString::from_rc(&func2),
                file: InternedString::from_rc(&file2),
                line: 7,
                col: 0,
            },
            || bump(&mut next),
        );
        assert_eq!(a, b, "content-equal Rcs must collapse to the same idx");
        assert_eq!(next, 1);
    }

    #[test]
    fn intern_frame_survives_table_growth() {
        // Provoke a resize: hashbrown::HashTable starts capacity 0, grows on insert.
        let mut table = FrameKeyTable::new();
        let mut cache = StringHashCache::default();
        let mut keys: Vec<(Rc<str>, Rc<str>)> = Vec::new();
        for i in 0..1024 {
            keys.push((Rc::from(format!("f{i}").as_str()), Rc::from("file.py")));
        }
        let mut next: u32 = 0;
        let bump = |next: &mut u32| {
            let i = *next;
            *next += 1;
            i
        };
        for (func, file) in &keys {
            intern_frame(
                &mut table,
                &mut cache,
                &FrameKeyRef::Python {
                    func: InternedString::from_rc(func),
                    file: InternedString::from_rc(file),
                    line: 0,
                    col: 0,
                },
                || bump(&mut next),
            );
        }
        // Re-look up every key: must hit (no extra builds).
        let next_before_relookup = next;
        for (func, file) in &keys {
            intern_frame(
                &mut table,
                &mut cache,
                &FrameKeyRef::Python {
                    func: InternedString::from_rc(func),
                    file: InternedString::from_rc(file),
                    line: 0,
                    col: 0,
                },
                || bump(&mut next),
            );
        }
        assert_eq!(
            next, next_before_relookup,
            "rehash on growth must preserve lookup hits"
        );
    }

    #[test]
    fn string_hash_cache_holds_strong_ref_to_pin_allocation() {
        // The cache must keep its source `Rc<str>` alive so the data pointer
        // can't be freed and reused by another allocation under us (ABA).
        // Verify the strong count goes up when we hash and stays up after the
        // caller drops their handle.
        let mut cache = StringHashCache::default();
        let s: Rc<str> = Rc::from("alpha");
        assert_eq!(Rc::strong_count(&s), 1);
        cache.hash_str(&s);
        assert_eq!(
            Rc::strong_count(&s),
            2,
            "cache must clone the Rc to pin the allocation"
        );
        // Caller drops their handle; cache's clone keeps the alloc alive.
        let weak = Rc::downgrade(&s);
        drop(s);
        assert!(
            weak.upgrade().is_some(),
            "cache pin should outlive the caller's Rc handle"
        );
    }

    #[test]
    fn string_hash_cache_returns_same_hash_for_distinct_rcs_with_equal_content() {
        let mut cache = StringHashCache::default();
        let a: Rc<str> = Rc::from("alpha");
        let b: Rc<str> = Rc::from("alpha");
        assert!(!Rc::ptr_eq(&a, &b));
        let ha = cache.hash_str(&a);
        let hb = cache.hash_str(&b);
        assert_eq!(ha, hb);
        assert_eq!(ha, FxBuildHasher.hash_one::<&str>("alpha"));
    }

    #[test]
    fn string_hash_cache_is_bounded() {
        let mut cache = StringHashCache::default();
        let strings: Vec<Rc<str>> = (0..=STRING_HASH_CACHE_CAPACITY)
            .map(|index| Rc::from(index.to_string()))
            .collect();

        for string in &strings {
            cache.hash_str(string);
        }

        assert_eq!(cache.map.len(), 1);
    }
}
