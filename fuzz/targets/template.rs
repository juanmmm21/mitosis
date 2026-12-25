#![no_main]
//! La plantilla que entrega el proceso de una máquina, que el invitado puede haber tomado.

use libfuzzer_sys::fuzz_target;
use mitosis_fuzz::blank_file;
use mt_vm::{Template, TemplateState};
use rustix::fs::{OFlags, SealFlags, fcntl_add_seals, fcntl_get_seals, fcntl_getfl, ftruncate};
use std::fs::File;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::sync::LazyLock;

const MEMORY: u64 = 2 << 20;
const DISK: u64 = 256 << 10;
const SEALS: SealFlags = SealFlags::WRITE
    .union(SealFlags::SHRINK)
    .union(SealFlags::GROW)
    .union(SealFlags::SEAL);

/// Ficheros que podría mandar, buenos y malos.
struct Files(Vec<OwnedFd>);

fn read_only(file: &File) -> OwnedFd {
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    File::open(path).expect("reopening").into()
}

fn sized(len: u64) -> File {
    let file = blank_file();
    ftruncate(&file, len).expect("size");
    file
}

static FILES: LazyLock<Files> = LazyLock::new(|| {
    let sealed = |len| {
        let file = sized(len);
        fcntl_add_seals(&file, SEALS).expect("seals");
        file
    };
    Files(vec![
        sealed(MEMORY).into(),
        read_only(&sized(DISK)),
        sized(MEMORY).into(),
        sized(DISK).into(),
        read_only(&sized(DISK + 1)),
        read_only(&sized(0)),
        read_only(&sized(i64::MAX as u64 & !4095)),
        sealed(4096).into(),
        sealed(MEMORY + 1).into(),
        File::open("/dev/null").expect("null").into(),
        File::open("/").expect("root").into(),
    ])
});

/// Lo que va delante de los dispositivos: una vCPU y ceros, que se entienden. Así no hay que acertarlo.
static PREFIX: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let mut bytes = vec![1];
    let is_whole = |bytes: &[u8]| {
        let read = postcard::take_from_bytes::<TemplateState>(bytes).map(|(_, rest)| rest.len());
        read == Ok(0)
    };
    while !is_whole(&bytes) {
        assert!(bytes.len() < 100_000, "zeros mean nothing");
        bytes.push(0);
    }
    // El último cero es cuántos dispositivos hay.
    bytes.pop();
    bytes
});

fuzz_target!(|input: (Vec<u8>, &[u8])| {
    let (choices, devices) = input;
    let bytes = [&PREFIX[..], devices].concat();
    let Ok(state) = postcard::from_bytes::<TemplateState>(&bytes) else {
        return;
    };
    let pool = &FILES.0;
    let mut files: Vec<OwnedFd> = Vec::new();
    for choice in choices.iter().take(250) {
        let file = &pool[usize::from(*choice) % pool.len()];
        files.push(file.try_clone().expect("dup"));
    }
    let Ok(template) = Template::import(state, files) else {
        return;
    };
    let (state, files) = template.export();
    let (memory, disk) = files.split_first().expect("no memory");
    let seals = fcntl_get_seals(memory).expect("seals");
    assert!(seals.contains(SEALS), "the memory can still change");
    for file in disk {
        let mode = fcntl_getfl(file).expect("flags") & OFlags::ACCMODE;
        assert_eq!(mode, OFlags::RDONLY, "the disk can still change");
    }
    let copies = files.iter().map(BorrowedFd::try_clone_to_owned);
    let files = copies.collect::<Result<_, _>>().expect("dup");
    Template::import(state, files).expect("an accepted template was refused");
});
