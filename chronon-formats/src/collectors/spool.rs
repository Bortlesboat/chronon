//! Bounded-memory per-thread record spooling for structured collectors.
//!
//! Spool directories own buffered record I/O and one pending record per
//! thread. Each collector defines its record encoding and coalescing policy.
//!
//! Records stream to disk during collection. Memory use stays bounded by
//! interned frames, one pending record per thread, and at most 64 buffered file
//! writers. Finalization rereads the spool instead of building sample history
//! in memory.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use super::output_fs::create_unique_sidecar;
#[cfg(test)]
use super::output_fs::sidecar_path;

pub(super) const IO_BUF_CAPACITY: usize = 256 * 1024;
const OPEN_WRITER_LIMIT: usize = 64;

#[inline]
pub(super) fn read_u64_opt(
    reader: &mut impl Read,
    truncated_msg: &'static str,
) -> io::Result<Option<u64>> {
    // EOF before the field is a clean end of records. EOF inside the field is
    // a corrupt record.
    let mut bytes = [0u8; 8];
    let mut read = 0usize;
    while read < bytes.len() {
        let n = reader.read(&mut bytes[read..])?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, truncated_msg));
        }
        read += n;
    }
    Ok(Some(u64::from_le_bytes(bytes)))
}

#[inline]
pub(super) fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

#[inline]
pub(super) fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

#[inline]
pub(super) fn read_i32(reader: &mut impl Read) -> io::Result<i32> {
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(i32::from_le_bytes(bytes))
}

#[inline]
fn read_and_validate_magic(
    reader: &mut impl Read,
    expected: &[u8],
    invalid_msg: &'static str,
) -> io::Result<()> {
    let mut buf = [0u8; 16];
    assert!(
        expected.len() <= buf.len(),
        "spool magic exceeds stack buffer"
    );
    let magic = &mut buf[..expected.len()];
    reader.read_exact(magic)?;
    if magic == expected {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, invalid_msg))
    }
}

/// Owns the sidecar directory used for per-thread collector spools.
pub(super) struct SpoolDir {
    path: PathBuf,
    writers: Rc<RefCell<WriterPool>>,
}

impl SpoolDir {
    pub(super) fn create(output_path: &Path) -> io::Result<Self> {
        let (path, ()) =
            create_unique_sidecar(output_path, "spool.d", |path| std::fs::create_dir(path))?;
        Ok(Self {
            path,
            writers: Rc::new(RefCell::new(WriterPool::default())),
        })
    }

    pub(super) fn create_spool<R: SpoolRecord>(
        &self,
        file_name: impl AsRef<Path>,
    ) -> io::Result<ThreadSpool<R>> {
        ThreadSpool::create(self.path.join(file_name), Rc::clone(&self.writers))
    }
}

impl Drop for SpoolDir {
    fn drop(&mut self) {
        self.writers.borrow_mut().close();
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Default)]
/// Keeps the first spool write failure so later operations cannot resume after
/// an unknown amount of data reached disk.
struct WriterPool {
    writers: HashMap<PathBuf, BufWriter<File>>,
    failure: Option<Arc<io::Error>>,
}

impl WriterPool {
    fn create(&mut self, path: &Path, magic: &[u8]) -> io::Result<()> {
        self.check_failure()?;
        let mut file = File::create(path).map_err(|error| self.remember_failure(error))?;
        if self.writers.len() < OPEN_WRITER_LIMIT {
            let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, file);
            writer
                .write_all(magic)
                .map_err(|error| self.remember_failure(error))?;
            self.writers.insert(path.to_path_buf(), writer);
        } else {
            file.write_all(magic)
                .map_err(|error| self.remember_failure(error))?;
        }
        Ok(())
    }

    fn write<R: SpoolRecord>(&mut self, path: &Path, record: &R) -> io::Result<()> {
        self.check_failure()?;
        if let Some(writer) = self.writers.get_mut(path) {
            return record
                .write_to(writer)
                .map_err(|error| self.remember_failure(error));
        }
        let mut file = OpenOptions::new()
            .append(true)
            .open(path)
            .map_err(|error| self.remember_failure(error))?;
        // Keep the cached set stable. Replacing one writer here makes a
        // round-robin workload above the limit reopen every spool.
        record
            .write_to(&mut file)
            .map_err(|error| self.remember_failure(error))
    }

    fn flush(&mut self, path: &Path) -> io::Result<()> {
        self.check_failure()?;
        let result = match self.writers.get_mut(path) {
            Some(writer) => writer.flush(),
            None => Ok(()),
        };
        result.map_err(|error| self.remember_failure(error))
    }

    fn check_failure(&self) -> io::Result<()> {
        match &self.failure {
            Some(error) => Err(io::Error::new(
                error.kind(),
                StickyIoError(Arc::clone(error)),
            )),
            None => Ok(()),
        }
    }

    fn remember_failure(&mut self, error: io::Error) -> io::Error {
        let error = Arc::new(error);
        let returned = io::Error::new(error.kind(), StickyIoError(Arc::clone(&error)));
        self.failure = Some(error);
        returned
    }

    fn close(&mut self) {
        self.writers.clear();
    }
}

/// A record that can be appended to and read from a thread spool.
///
/// `read_from` returns `Ok(false)` only for clean EOF before a record starts.
pub(super) trait SpoolRecord: Default {
    const MAGIC: &'static [u8];
    const INVALID_MAGIC: &'static str;

    fn write_to<W: Write>(&self, writer: &mut W) -> io::Result<()>;
    /// Replace `record` with the next value, or report clean end of stream.
    fn read_from<R: Read>(reader: &mut R, record: &mut Self) -> io::Result<bool>;
}

#[derive(Debug)]
struct StickyIoError(Arc<io::Error>);

impl fmt::Display for StickyIoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for StickyIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Disk-backed records for one thread, with one pending record for coalescing.
///
/// Replacing a pending record writes the old one first. Callers must flush
/// before reading. The record buffer passed to `for_each_record` is reused.
pub(super) struct ThreadSpool<R: SpoolRecord> {
    path: PathBuf,
    writers: Rc<RefCell<WriterPool>>,
    pending: Option<R>,
}

impl<R: SpoolRecord> ThreadSpool<R> {
    fn create(path: PathBuf, writers: Rc<RefCell<WriterPool>>) -> io::Result<Self> {
        writers.borrow_mut().create(&path, R::MAGIC)?;
        Ok(Self {
            path,
            writers,
            pending: None,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn coalesce_pending_with(
        &mut self,
        coalesce: impl FnOnce(&mut R) -> bool,
    ) -> io::Result<bool> {
        self.check_failure()?;
        Ok(self.pending.as_mut().is_some_and(coalesce))
    }

    pub(super) fn replace_pending_with(
        &mut self,
        record: impl FnOnce(Option<R>) -> R,
    ) -> io::Result<()> {
        let previous = self.flush_pending()?;
        self.pending = Some(record(previous));
        Ok(())
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.flush_pending()?;
        self.writers.borrow_mut().flush(&self.path)
    }

    /// Visit records after [`Self::flush`] has committed the pending slot and
    /// buffered bytes to disk.
    pub(super) fn for_each_record(
        &self,
        mut visit: impl FnMut(&R) -> io::Result<()>,
    ) -> io::Result<usize> {
        self.writers.borrow_mut().flush(&self.path)?;
        let file = File::open(&self.path)?;
        let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, file);
        read_and_validate_magic(&mut reader, R::MAGIC, R::INVALID_MAGIC)?;

        let mut count = 0;
        let mut record = R::default();
        while R::read_from(&mut reader, &mut record)? {
            visit(&record)?;
            count += 1;
        }
        Ok(count)
    }

    fn flush_pending(&mut self) -> io::Result<Option<R>> {
        self.check_failure()?;
        let pending = self.pending.take();
        if let Some(pending) = &pending {
            self.writers.borrow_mut().write(&self.path, pending)?;
        }
        Ok(pending)
    }

    fn check_failure(&self) -> io::Result<()> {
        self.writers.borrow().check_failure()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::error::Error as _;
    use std::fmt;

    use super::*;

    #[derive(Default)]
    struct FailingRecord;

    #[derive(Debug)]
    struct InjectedFailure;

    impl fmt::Display for InjectedFailure {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("injected failure")
        }
    }

    impl std::error::Error for InjectedFailure {}

    impl SpoolRecord for FailingRecord {
        const MAGIC: &'static [u8] = b"CHFAIL1";
        const INVALID_MAGIC: &'static str = "invalid failing spool header";

        fn write_to<W: Write>(&self, _writer: &mut W) -> io::Result<()> {
            Err(io::Error::other(InjectedFailure))
        }

        fn read_from<R: Read>(_reader: &mut R, _record: &mut Self) -> io::Result<bool> {
            Ok(false)
        }
    }

    #[derive(Default)]
    struct NumberRecord(u64);

    impl SpoolRecord for NumberRecord {
        const MAGIC: &'static [u8] = b"CHNUM1";
        const INVALID_MAGIC: &'static str = "invalid number spool header";

        fn write_to<W: Write>(&self, writer: &mut W) -> io::Result<()> {
            writer.write_all(&self.0.to_le_bytes())
        }

        fn read_from<R: Read>(reader: &mut R, record: &mut Self) -> io::Result<bool> {
            let Some(value) = read_u64_opt(reader, "truncated number spool record")? else {
                return Ok(false);
            };
            record.0 = value;
            Ok(true)
        }
    }

    #[test]
    fn spool_directory_preserves_pre_existing_sidecar() {
        let parent = tempfile::tempdir().unwrap();
        let output = parent.path().join("profile.json");
        let existing = sidecar_path(&output, "spool.d");
        std::fs::create_dir(&existing).unwrap();
        let marker = existing.join("keep-me");
        std::fs::write(&marker, b"user data").unwrap();

        let spool_dir = SpoolDir::create(&output).unwrap();
        let owned = spool_dir.path.clone();
        assert_ne!(owned, existing);
        assert_eq!(std::fs::read(&marker).unwrap(), b"user data");

        drop(spool_dir);
        assert!(!owned.exists());
        assert_eq!(std::fs::read(&marker).unwrap(), b"user data");
    }

    #[test]
    fn writer_limit_preserves_every_spool() {
        let temp = tempfile::tempdir().unwrap();
        let writers = Rc::new(RefCell::new(WriterPool::default()));
        let mut spools = (0..=OPEN_WRITER_LIMIT)
            .map(|index| {
                ThreadSpool::<NumberRecord>::create(
                    temp.path().join(index.to_string()),
                    Rc::clone(&writers),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();

        for value in 0..2 {
            for (index, spool) in spools.iter_mut().enumerate() {
                spool
                    .replace_pending_with(|_| NumberRecord(index as u64 * 10 + value))
                    .unwrap();
            }
        }
        for spool in &mut spools {
            spool.flush().unwrap();
        }

        assert_eq!(writers.borrow().writers.len(), OPEN_WRITER_LIMIT);
        for (index, spool) in spools.iter().enumerate() {
            let mut values = Vec::new();
            assert_eq!(
                spool
                    .for_each_record(|record| {
                        values.push(record.0);
                        Ok(())
                    })
                    .unwrap(),
                2
            );
            assert_eq!(values, [index as u64 * 10, index as u64 * 10 + 1]);
        }
    }

    #[test]
    fn write_failure_poison_is_sticky() {
        let path = std::env::temp_dir().join(format!(
            "chronon-spool-failure-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let writers = Rc::new(RefCell::new(WriterPool::default()));
        let mut spool = ThreadSpool::<FailingRecord>::create(path.clone(), writers).unwrap();
        spool.replace_pending_with(|_| FailingRecord).unwrap();

        let first = spool.flush().unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::Other);
        assert!(error_chain_contains_injected_failure(&first));

        let repeated = spool.flush().unwrap_err();
        assert_eq!(repeated.kind(), io::ErrorKind::Other);
        assert!(error_chain_contains_injected_failure(&repeated));

        let called = Cell::new(false);
        assert_eq!(
            spool
                .replace_pending_with(|_| {
                    called.set(true);
                    FailingRecord
                })
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
        assert!(!called.get());

        let called = Cell::new(false);
        assert_eq!(
            spool
                .coalesce_pending_with(|_| {
                    called.set(true);
                    true
                })
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
        assert!(!called.get());
        assert_eq!(
            spool.for_each_record(|_| Ok(())).unwrap_err().kind(),
            io::ErrorKind::Other
        );

        drop(spool);
        let _ = std::fs::remove_file(path);
    }

    fn error_chain_contains_injected_failure(error: &io::Error) -> bool {
        let mut source = error.source();
        while let Some(current) = source {
            if current.is::<InjectedFailure>() {
                return true;
            }
            if current
                .downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
                .is_some_and(|inner| inner.is::<InjectedFailure>())
            {
                return true;
            }
            source = current.source();
        }
        false
    }
}
