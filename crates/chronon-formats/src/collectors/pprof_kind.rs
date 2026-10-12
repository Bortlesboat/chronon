/// Measurement named by a local pprof profile.
///
/// The collector uses this choice for the sample and period type. It does not
/// filter samples by thread status; capture policy selects samples upstream.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PprofProfileKind {
    /// CPU time sampled while a thread was running.
    Cpu,
    /// Wall-clock time sampled across all included threads.
    #[default]
    Wall,
    /// Time sampled while a Python thread held the GIL.
    Gil,
    /// Time sampled while a Python thread had an active exception.
    Exception,
}
