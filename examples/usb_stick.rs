//! A 16 MB USB stick that lives in memory, or in a file: `cargo run --example usb_stick -- stick.img`
//!
//! It comes formatted, with a README.TXT on it. USB mass storage, bulk-only transport, SCSI commands.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt;

use virtualusb::{Descriptors, Device, Host, Server, Setup, Stall};

const FROM_DISK: u8 = 0x81;

const INTERFACES: &[u8] = &[
    9, 4, 0, 0, 2, 8, 6, 0x50, 0, // mass storage, scsi, bulk only
    7, 5, FROM_DISK, 2, 64, 0, 0, //
    7, 5, 0x02, 2, 64, 0, 0,
];

const SECTOR: usize = 512;
const SECTORS: usize = 32768;

const WELCOME: &[u8] = b"This USB stick does not exist.\r\n";

enum Storage {
    Memory(Vec<u8>),
    File(File, usize),
}

impl Storage {
    fn open(path: &str) -> io::Result<Self> {
        let file = match OpenOptions::new().read(true).write(true).create_new(true).open(path) {
            Ok(new) => {
                new.write_all_at(&blank_disk(), 0)?;
                new
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => OpenOptions::new().read(true).write(true).open(path)?,
            Err(e) => return Err(e),
        };
        let sectors = file.metadata()?.len() as usize / SECTOR;
        Ok(Self::File(file, sectors))
    }

    fn sectors(&self) -> usize {
        match self {
            Self::Memory(data) => data.len() / SECTOR,
            Self::File(_, sectors) => *sectors,
        }
    }

    fn read(&self, at: usize, length: usize) -> io::Result<Vec<u8>> {
        match self {
            Self::Memory(data) => Ok(data[at..at + length].to_vec()),
            Self::File(file, _) => {
                let mut out = vec![0; length];
                file.read_exact_at(&mut out, at as u64)?;
                Ok(out)
            }
        }
    }

    fn write(&mut self, at: usize, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Memory(data) => data[at..at + bytes.len()].copy_from_slice(bytes),
            Self::File(file, _) => file.write_all_at(bytes, at as u64)?,
        }
        Ok(())
    }
}

/// Why a command failed: sense key, additional sense code.
type Sense = (u8, u8);
const NO_ERROR: Sense = (0, 0);
const NO_MEDIUM: Sense = (2, 0x3a);
const MEDIUM_ERROR: Sense = (3, 0x11);
const UNKNOWN_COMMAND: Sense = (5, 0x20);
const OUT_OF_RANGE: Sense = (5, 0x21);

/// A command, as wrapped for the bulk-only transport.
struct Command {
    tag: [u8; 4],
    /// How much data the computer will send or expects to get.
    length: usize,
    from_disk: bool,
    scsi: [u8; 16],
}

impl Command {
    fn parse(wrapper: &[u8]) -> Option<Self> {
        if wrapper.len() != 31 || &wrapper[..4] != b"USBC" {
            return None;
        }
        Some(Self {
            tag: wrapper[4..8].try_into().ok()?,
            length: u32::from_le_bytes(wrapper[8..12].try_into().ok()?) as usize,
            from_disk: wrapper[12] & 0x80 != 0,
            scsi: wrapper[15..31].try_into().ok()?,
        })
    }
}

struct Stick {
    descriptors: Descriptors,
    storage: Storage,
    host: Option<Host>,
    /// A write whose data is still arriving.
    writing: Option<(Command, Vec<u8>)>,
    ejected: bool,
    sense: Sense,
}

impl Stick {
    fn new(storage: Storage) -> Self {
        let descriptors = Descriptors::new(0x1209, 0x0001, ["virtualusb", "Virtual USB stick", "000000000001"], INTERFACES);
        Self { descriptors, storage, host: None, writing: None, ejected: false, sense: NO_ERROR }
    }

    /// Runs a command that sends data to the computer, or none at all.
    fn run(&mut self, scsi: &[u8; 16]) -> Result<Vec<u8>, Sense> {
        match scsi[0] {
            // request sense
            0x03 => {
                let (key, code) = std::mem::replace(&mut self.sense, NO_ERROR);
                let mut out = vec![0; 18];
                (out[0], out[2], out[7], out[12]) = (0x70, key, 10, code);
                return Ok(out);
            }
            // inquiry: a removable disk
            0x12 if scsi[1] & 1 == 0 => {
                return Ok([&[0, 0x80, 4, 2, 31, 0, 0, 0][..], b"virtual ", b"USB stick       ", b"1.0 "].concat());
            }
            _ if self.ejected => return Err(NO_MEDIUM),
            _ => {}
        }
        match scsi[0] {
            // test unit ready, prevent removal, verify, synchronize cache
            0x00 | 0x1e | 0x2f | 0x35 => Ok(Vec::new()),
            // mode sense, 6 and 10 bytes long: no pages, writable
            0x1a => Ok(vec![3, 0, 0, 0]),
            0x5a => Ok(vec![0, 6, 0, 0, 0, 0, 0, 0]),
            // start or stop, and maybe eject
            0x1b => {
                self.ejected = scsi[4] & 3 == 2;
                Ok(Vec::new())
            }
            // read capacity
            0x25 => Ok([(self.storage.sectors() as u32 - 1).to_be_bytes(), (SECTOR as u32).to_be_bytes()].concat()),
            // read
            0x28 => {
                let (at, length) = self.range(scsi)?;
                self.storage.read(at, length).map_err(|_| MEDIUM_ERROR)
            }
            _ => Err(UNKNOWN_COMMAND),
        }
    }

    /// The bytes a read or write is about.
    fn range(&self, scsi: &[u8; 16]) -> Result<(usize, usize), Sense> {
        let first = u32::from_be_bytes([scsi[2], scsi[3], scsi[4], scsi[5]]) as usize;
        let count = u16::from_be_bytes([scsi[7], scsi[8]]) as usize;
        if first + count > self.storage.sectors() { Err(OUT_OF_RANGE) } else { Ok((first * SECTOR, count * SECTOR)) }
    }

    fn write(&mut self, command: &Command, data: &[u8]) -> Result<(), Sense> {
        if self.ejected {
            return Err(NO_MEDIUM);
        }
        if command.scsi[0] != 0x2a {
            return Err(UNKNOWN_COMMAND);
        }
        let (at, length) = self.range(&command.scsi)?;
        self.storage.write(at, &data[..length.min(data.len())]).map_err(|_| MEDIUM_ERROR)
    }

    fn finish(&mut self, command: &Command, result: Result<usize, Sense>) {
        let Some(host) = &self.host else { return };
        if let Err(sense) = result {
            self.sense = sense;
        }
        let missing = (command.length - result.unwrap_or(0)) as u32;
        host.send(FROM_DISK, &[b"USBS", &command.tag[..], &missing.to_le_bytes(), &[u8::from(result.is_err())]].concat());
    }
}

impl Device for Stick {
    fn descriptors(&self) -> &Descriptors {
        &self.descriptors
    }

    fn attached(&mut self, host: Host) {
        self.host = Some(host);
        self.writing = None;
        self.ejected = false;
    }

    fn control(&mut self, setup: Setup, _data: &[u8]) -> Result<Vec<u8>, Stall> {
        match (setup.request_type, setup.request) {
            // the number of the last disk
            (0xa1, 0xfe) => Ok(vec![0]),
            // start over
            (0x21, 0xff) => {
                self.writing = None;
                Ok(Vec::new())
            }
            _ => Err(Stall),
        }
    }

    fn received(&mut self, _endpoint: u8, data: &[u8]) {
        let (command, buffer) = match self.writing.take() {
            Some((command, mut buffer)) => {
                buffer.extend(data);
                (command, buffer)
            }
            None => match Command::parse(data) {
                Some(command) => (command, Vec::new()),
                None => return,
            },
        };
        if command.length > 0 && !command.from_disk {
            if buffer.len() < command.length {
                self.writing = Some((command, buffer));
                return;
            }
            let result = self.write(&command, &buffer).map(|()| command.length);
            return self.finish(&command, result);
        }
        let result = self.run(&command.scsi).map(|mut data| {
            data.truncate(command.length);
            data
        });
        if let Some(host) = self.host.as_ref().filter(|_| command.length > 0) {
            match &result {
                Ok(data) if !data.is_empty() => host.send(FROM_DISK, data),
                _ => host.stall(FROM_DISK),
            };
        }
        self.finish(&command, result.map(|data| data.len()));
    }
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

fn main() -> io::Result<()> {
    let storage = match std::env::args().nth(1) {
        Some(path) => Storage::open(&path)?,
        None => Storage::Memory(blank_disk()),
    };
    Server::bind("virtualusb", "127.0.0.1:7575")?.plug(Stick::new(storage)).run()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stick() -> Stick {
        Stick::new(Storage::Memory(blank_disk()))
    }

    fn command(code: u8, sector: u32, count: u8) -> [u8; 16] {
        let mut scsi = [0; 16];
        scsi[0] = code;
        scsi[2..6].copy_from_slice(&sector.to_be_bytes());
        scsi[8] = count;
        scsi
    }

    /// Sends a write the way a computer does, with its data in pieces of `piece` bytes.
    fn write(stick: &mut Stick, sector: u32, data: &[u8], piece: usize) {
        let scsi = command(0x2a, sector, (data.len() / SECTOR) as u8);
        let wrapper = [&b"USBC"[..], &[1, 2, 3, 4], &(data.len() as u32).to_le_bytes(), &[0, 0, 10], &scsi].concat();
        stick.received(2, &wrapper);
        data.chunks(piece).for_each(|part| stick.received(2, part));
    }

    #[test]
    fn reports_its_size() {
        assert_eq!(stick().run(&command(0x25, 0, 0)).unwrap(), [0, 0, 0x7f, 0xff, 0, 0, 2, 0]);
    }

    #[test]
    fn what_is_written_reads_back() {
        let data: Vec<u8> = (0..4 * SECTOR).map(|i| (i % 251) as u8).collect();
        for piece in [64, 1000, data.len()] {
            let mut stick = stick();
            write(&mut stick, 1000, &data, piece);
            assert_eq!(stick.run(&command(0x28, 1000, 4)).unwrap(), data);
            assert_eq!(stick.run(&command(0x28, 1004, 1)).unwrap(), [0; SECTOR]);
            assert!(stick.writing.is_none());
        }
    }

    #[test]
    fn the_end_of_the_disk_is_the_end() {
        let mut stick = stick();
        assert!(stick.run(&command(0x28, 32767, 1)).is_ok());
        assert_eq!(stick.run(&command(0x28, 32767, 2)), Err(OUT_OF_RANGE));
        assert_eq!(stick.run(&command(0x28, u32::MAX, 1)), Err(OUT_OF_RANGE));
        assert_eq!(stick.run(&command(0xff, 0, 0)), Err(UNKNOWN_COMMAND));
    }

    #[test]
    fn an_ejected_stick_has_no_medium() {
        let mut stick = stick();
        let mut eject = command(0x1b, 0, 0);
        eject[4] = 2;
        stick.run(&eject).unwrap();
        assert_eq!(stick.run(&command(0x00, 0, 0)), Err(NO_MEDIUM));
        assert_eq!(stick.run(&command(0x28, 0, 1)), Err(NO_MEDIUM));
    }
}
