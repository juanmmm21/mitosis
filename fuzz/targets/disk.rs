#![no_main]
//! Peticiones de disco hostiles, y una copia del disco que tiene que decir lo mismo que él.

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use mitosis_fuzz::{Act, BUFFERS, Guest, Part, Race, Tampering, blank_file};
use mt_devices::{BLOCK_SIZE, BlankLayer, Block, Image, Overlay};
use std::io::Write;
use std::os::fd::BorrowedFd;

const BLOCKS: usize = 70;

#[derive(Arbitrary, Debug)]
enum Step {
    Any(Act),
    /// Una petición como las de Linux.
    Request {
        kind: u8,
        sector: u16,
        data: u16,
        len: u16,
        race: Option<Race>,
    },
    Freeze(Tampering),
}

fn contents(disk: &Overlay) -> Vec<u8> {
    let mut all = vec![0; disk.size() as usize];
    disk.read_at(0, &mut all).expect("reading the whole disk");
    all
}

fn wake(disk: Block, tampering: &Tampering) -> Option<Block> {
    let disk = disk.into_disk();
    let before = contents(&disk);
    let image = disk.freeze().expect("freezing the disk");
    let (state, files) = image.export();
    let state = tampering.apply(&state)?;
    let copies = files.iter().map(BorrowedFd::try_clone_to_owned);
    let files = copies.collect::<Result<_, _>>().expect("dup");
    let image = tampering.judge(Image::import(state, files))?;
    let layer = BlankLayer::new(blank_file()).expect("layer");
    let disk = Overlay::new(image, layer).expect("clone");
    assert!(!tampering.is_empty() || contents(&disk) == before);
    Some(Block::new(disk))
}

fuzz_target!(|steps: Vec<Step>| {
    let mut base = blank_file();
    for block in 0..BLOCKS {
        base.write_all(&[block as u8; BLOCK_SIZE as usize])
            .expect("base");
    }
    let base = BlankLayer::new(base).expect("base").read_only;
    let image = Image::new(base).expect("image");
    let layer = BlankLayer::new(blank_file()).expect("layer");
    let mut guest = Guest::new(Block::new(Overlay::new(image, layer).expect("disk")));

    for step in steps {
        let done = match step {
            Step::Any(act) => guest.act(act),
            Step::Request {
                kind,
                sector,
                data,
                len,
                race,
            } => {
                let mut header = [0; 16];
                header[0] = kind;
                header[8..10].copy_from_slice(&sector.to_le_bytes());
                guest.ram.put(BUFFERS, &header);
                let part = |address: u64, len, writable| Part {
                    address: address as u32,
                    len,
                    writable,
                };
                guest.submit(
                    0,
                    &[
                        part(BUFFERS, 16, false),
                        part(BUFFERS + 32 + u64::from(data), len, kind != 1),
                        part(BUFFERS + 16, 1, true),
                    ],
                    race,
                )
            }
            Step::Freeze(tampering) => {
                match guest.freeze(&tampering, |disk| wake(disk, &tampering)) {
                    Ok(Some(clone)) => {
                        guest = clone;
                        Ok(())
                    }
                    _ => return,
                }
            }
        };
        if done.is_err() {
            return;
        }
    }
});
