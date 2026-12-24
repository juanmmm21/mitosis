use std::io;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{operation} failed: {source}")]
    Os {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("the process already has {0} threads, too late to enclose it")]
    TooLateToEnclose(usize),
    #[error("unsupported KVM API version {0}")]
    ApiVersion(i32),
    #[error("this kernel's KVM lacks {0}")]
    MissingCapability(&'static str),
    #[error("guest memory size {0} is not a positive multiple of 4096")]
    MemorySize(u64),
    #[error("the received guest memory is not sealed, so it could still change")]
    UnsealedMemory,
    #[error("guest range {address:#x}+{len:#x} is outside its memory")]
    OutOfBounds { address: u64, len: u64 },
    #[error("too many cpuid entries: {0}")]
    TooManyCpuidEntries(usize),
    #[error("KVM rejected MSR {0:#x}")]
    MsrRejected(u32),
    #[error("the vCPU has an unfinished exit, so its state cannot be saved")]
    UnfinishedExit,
    #[error("the saved state does not fit this machine: {0}")]
    IncompatibleState(&'static str),
    #[error("KVM returned an inconsistent exit: {0}")]
    MalformedExit(&'static str),
}

impl Error {
    pub(crate) fn last_os(operation: &'static str) -> Self {
        Self::Os {
            operation,
            source: io::Error::last_os_error(),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
