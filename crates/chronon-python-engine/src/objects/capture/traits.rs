use super::{
    model::{ChildAddresses, ObjectInfo},
    CaptureBudget,
};
use crate::preview::{MissingData, SimpleValue};
use crate::Result;
use chronon_process::{ProcessMemory, RemoteAddress};

/// A bounded physical reader. None terminates the scan with explicit coverage.
pub(in crate::objects) trait ChildReader<P: ProcessMemory> {
    fn next(&mut self, handle: &P, budget: &CaptureBudget) -> Result<Option<ChildAddresses>>;

    /// Logical extent from the same validated header used by this cursor.
    fn exact_count(&self) -> Option<usize> {
        None
    }

    /// Valid after next returns None. A quota alone never proves missing data.
    fn completion(&self) -> MissingData {
        MissingData::None
    }
}

/// Small reader interface for production decoders and deterministic test readers.
pub(in crate::objects) trait ObjectReader<P: ProcessMemory> {
    /// Read classification/header facts only, without child entries or attribute values.
    fn read_info(&mut self, handle: &P, addr: RemoteAddress) -> Result<ObjectInfo>;
    fn open_children(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        info: &ObjectInfo,
    ) -> Result<Option<Box<dyn ChildReader<P>>>>;
    fn read_scalar(
        &mut self,
        handle: &P,
        addr: RemoteAddress,
        info: &ObjectInfo,
    ) -> Result<SimpleValue>;
}
