use crate::boot::MAX_CPUS;
use crate::dump::RegisterDump;
use mt_devices::virtio::QueueError;
use std::io;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Kvm(#[from] mt_kvm::Error),
    #[error("kernel image is not a usable x86_64 vmlinux: {0}")]
    Kernel(&'static str),
    #[error("guest memory of {size:#x} bytes does not work: {reason}")]
    Memory { size: u64, reason: &'static str },
    #[error("kernel command line does not fit in {0} bytes or contains a NUL")]
    CommandLine(usize),
    #[error("a file of {0} bytes does not fit in an initramfs")]
    InitramfsFile(usize),
    #[error("writing the guest console failed: {0}")]
    Console(#[source] io::Error),
    #[error("a machine can have from 1 to {MAX_CPUS} CPUs, not {0}")]
    Cpus(u8),
    #[error("a machine with more than one CPU cannot be frozen")]
    SeveralCpus,
    #[error("a machine cannot have more than {0} devices")]
    TooManyDevices(usize),
    #[error("the guest misused its {name}: {source}")]
    Device {
        name: &'static str,
        #[source]
        source: QueueError,
    },
    #[error("a clone needs a new {0} if its template had one, and only then")]
    PartMismatch(&'static str),
    #[error("preparing the layers of a disk failed: {0}")]
    Layer(#[source] io::Error),
    #[error("the template does not add up: {0}")]
    Template(&'static str),
    #[error("the guest memory is still in use")]
    MemoryInUse,
    #[error("waiting on the {name} failed: {source}")]
    Waiting {
        name: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("vCPU {cpu} stopped: {reason}\n{registers}")]
    Crashed {
        cpu: usize,
        reason: String,
        registers: Box<RegisterDump>,
    },
    #[error("vCPU {cpu} stopped: {reason} (the processor discarded the registers)")]
    CrashedWithoutTrace { cpu: usize, reason: String },
}

pub type Result<T> = std::result::Result<T, Error>;
