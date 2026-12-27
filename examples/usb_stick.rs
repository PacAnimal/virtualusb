//! A 16 MB USB stick that lives in memory, or in a file: `cargo run --example usb_stick -- stick.img`
//!
//! It comes formatted, with a README.TXT on it.

mod common;

use std::fs::OpenOptions;
use std::io::{self, ErrorKind, Write};

use virtualusb::Device;
use virtualusb::class::storage::{Disk, SECTOR, Storage};

const SECTORS: usize = 32768;

const WELCOME: &[u8] = b"This USB stick does not exist.\r\n";

fn main() -> io::Result<()> {
    let Some(path) = common::argument() else { return serve(blank_disk()) };
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    serve(match options.clone().create_new(true).open(&path) {
        Ok(mut new) => {
            new.write_all(&blank_disk())?;
            new
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => options.open(&path)?,
        Err(e) => return Err(e),
    })
}

fn serve(disk: impl Disk) -> io::Result<()> {
    let device = Device::new(0x1209, 0x0001, ["virtualusb", "Virtual USB stick", "000000000001"]);
    common::serve(device.function(Storage::new("virtual", "USB stick", disk)?))
}

/// An empty FAT16 file system, but for the readme.
fn blank_disk() -> Vec<u8> {
    const RESERVED: usize = 1;
    const FAT_SECTORS: usize = 32;
    const ROOT_ENTRIES: usize = 512;
    const ROOT: usize = (RESERVED + 2 * FAT_SECTORS) * SECTOR;
    const DATA: usize = ROOT + ROOT_ENTRIES * 32;

    let word = |n: usize| (n as u16).to_le_bytes();
    let boot = [
        &[0xeb, 0x3c, 0x90][..],
        b"VIRTUAL ",
        &word(SECTOR),
        &[4], // sectors in a cluster
        &word(RESERVED),
        &[2], // copies of the table
        &word(ROOT_ENTRIES),
        &word(SECTORS),
        &[0xf8],
        &word(FAT_SECTORS),
        &word(32),
        &word(64),
        &[0; 8],
        &[0x80, 0, 0x29, 1, 2, 3, 4],
        b"VIRTUAL    ",
        b"FAT16   ",
    ]
    .concat();
    let entry = |name: &[u8; 11], kind: u8, cluster: usize, size: usize| {
        // dated 1 january 2026
        let date = word((2026 - 1980) << 9 | 1 << 5 | 1);
        [&name[..], &[kind, 0, 0, 0, 0], &date, &date, &[0; 4], &date, &word(cluster), &(size as u32).to_le_bytes()].concat()
    };
    let root = [entry(b"VIRTUAL    ", 0x08, 0, 0), entry(b"README  TXT", 0x20, 2, WELCOME.len())].concat();

    let mut disk = vec![0; SECTORS * SECTOR];
    let mut put = |at: usize, bytes: &[u8]| disk[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, &boot);
    put(510, &[0x55, 0xaa]);
    for copy in 0..2 {
        // two reserved entries, then the readme's only cluster
        put((RESERVED + copy * FAT_SECTORS) * SECTOR, &[0xf8, 0xff, 0xff, 0xff, 0xff, 0xff]);
    }
    put(ROOT, &root);
    put(DATA, WELCOME);
    disk
}
