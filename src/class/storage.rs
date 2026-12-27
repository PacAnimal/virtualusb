//! Disks: USB sticks and the like (mass storage, bulk-only transport, SCSI commands).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::{Control, Function, Host, Layout, Received};

pub const SECTOR: usize = 512;

/// What is on the disk. `at` is in bytes, and reads and writes are whole sectors within the size.
///
/// The computer waits while a call takes its time.
pub trait Disk: Send + 'static {
    /// In bytes, a multiple of [`SECTOR`], up to 2 TB. The rest is left out. Asked for when the disk is made.
    fn size(&mut self) -> io::Result<u64>;

    fn read(&mut self, at: u64, into: &mut [u8]) -> io::Result<()>;

    fn write(&mut self, at: u64, data: &[u8]) -> io::Result<()>;

    /// The computer wants everything stored safely.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A disk in memory.
impl Disk for Vec<u8> {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.len() as u64)
    }

    fn read(&mut self, at: u64, into: &mut [u8]) -> io::Result<()> {
        let at = at as usize;
        into.copy_from_slice(&self[at..at + into.len()]);
        Ok(())
    }

    fn write(&mut self, at: u64, data: &[u8]) -> io::Result<()> {
        let at = at as usize;
        self[at..at + data.len()].copy_from_slice(data);
        Ok(())
    }
}

/// A disk image.
impl Disk for File {
    fn size(&mut self) -> io::Result<u64> {
        self.seek(SeekFrom::End(0))
    }

    fn read(&mut self, at: u64, into: &mut [u8]) -> io::Result<()> {
        self.seek(SeekFrom::Start(at))?;
        self.read_exact(into)
    }

    fn write(&mut self, at: u64, data: &[u8]) -> io::Result<()> {
        self.seek(SeekFrom::Start(at))?;
        self.write_all(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sync_data()
    }
}

/// Why a command failed: sense key, additional sense code.
type Sense = (u8, u8);
const NO_ERROR: Sense = (0, 0);
const NO_MEDIUM: Sense = (2, 0x3a);
const READ_ERROR: Sense = (3, 0x11);
const WRITE_ERROR: Sense = (3, 0x0c);
const UNKNOWN_COMMAND: Sense = (5, 0x20);
const OUT_OF_RANGE: Sense = (5, 0x21);
const WRITE_PROTECTED: Sense = (7, 0x27);

/// A command, as wrapped for the bulk-only transport.
struct Command {
    tag: [u8; 4],
    /// How much data the computer will send or expects to get.
    length: usize,
    to_computer: bool,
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
            to_computer: wrapper[12] & 0x80 != 0,
            scsi: wrapper[15..31].try_into().ok()?,
        })
    }
}

/// A command whose data is still arriving.
struct Writing {
    command: Command,
    /// Where the data goes and how much there should be, or why it goes nowhere.
    target: Result<(u64, usize), Sense>,
    /// How much has arrived. Only what is of use is kept.
    arrived: usize,
    data: Vec<u8>,
}

pub struct Storage<D> {
    disk: D,
    sectors: u64,
    name: [u8; 24],
    read_only: bool,
    host: Option<Host>,
    to_computer: u8,
    writing: Option<Writing>,
    ejected: bool,
    sense: Sense,
}

impl<D: Disk> Storage<D> {
    /// `vendor` is up to 8 characters and `product` up to 16, in ASCII, by which the computer may list the disk.
    pub fn new(vendor: &str, product: &str, mut disk: D) -> io::Result<Self> {
        let sectors = (disk.size()? / SECTOR as u64).min(u32::MAX.into());
        if sectors == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a disk smaller than a sector"));
        }
        let mut name = [b' '; 24];
        let printable = |s: &str| s.bytes().filter(|b| (b' '..=b'~').contains(b)).collect::<Vec<_>>();
        name[..8].iter_mut().zip(printable(vendor)).for_each(|(to, from)| *to = from);
        name[8..].iter_mut().zip(printable(product)).for_each(|(to, from)| *to = from);
        Ok(Self { disk, sectors, name, read_only: false, host: None, to_computer: 0, writing: None, ejected: false, sense: NO_ERROR })
    }

    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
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
            0x12 if scsi[1] & 1 == 0 => return Ok([&[0, 0x80, 4, 2, 31, 0, 0, 0][..], &self.name, b"1.0 "].concat()),
            _ if self.ejected && scsi[0] != 0x1b => return Err(NO_MEDIUM),
            _ => {}
        }
        let protected = if self.read_only { 0x80 } else { 0 };
        match scsi[0] {
            // test unit ready, prevent removal, verify
            0x00 | 0x1e | 0x2f => Ok(Vec::new()),
            // synchronize cache
            0x35 => self.disk.flush().map(|()| Vec::new()).map_err(|_| WRITE_ERROR),
            // mode sense, 6 and 10 bytes long: no pages
            0x1a => Ok(vec![3, 0, protected, 0]),
            0x5a => Ok(vec![0, 6, 0, protected, 0, 0, 0, 0]),
            // start or stop, and maybe eject
            0x1b => {
                self.ejected = match scsi[4] & 3 {
                    2 => true,
                    3 => false,
                    _ => self.ejected,
                };
                if self.ejected {
                    // nothing to do about it if this fails
                    let _ = self.disk.flush();
                }
                Ok(Vec::new())
            }
            // read capacity
            0x25 => Ok([(self.sectors as u32 - 1).to_be_bytes(), (SECTOR as u32).to_be_bytes()].concat()),
            // read
            0x28 => {
                let (at, length) = self.range(scsi)?;
                let mut data = vec![0; length];
                self.disk.read(at, &mut data).map_err(|_| READ_ERROR)?;
                Ok(data)
            }
            _ => Err(UNKNOWN_COMMAND),
        }
    }

    /// The bytes a read or write is about.
    fn range(&self, scsi: &[u8; 16]) -> Result<(u64, usize), Sense> {
        let first = u64::from(u32::from_be_bytes([scsi[2], scsi[3], scsi[4], scsi[5]]));
        let count = u16::from_be_bytes([scsi[7], scsi[8]]);
        if first + u64::from(count) > self.sectors { Err(OUT_OF_RANGE) } else { Ok((first * SECTOR as u64, usize::from(count) * SECTOR)) }
    }

    /// Where the data that comes with a command goes.
    fn target(&self, scsi: &[u8; 16]) -> Result<(u64, usize), Sense> {
        match scsi[0] {
            _ if self.ejected => Err(NO_MEDIUM),
            0x2a if self.read_only => Err(WRITE_PROTECTED),
            0x2a => self.range(scsi),
            _ => Err(UNKNOWN_COMMAND),
        }
    }

    fn arrived(&mut self, mut writing: Writing, data: &[u8]) {
        let wanted = writing.target.map_or(0, |(_, length)| length.min(writing.command.length));
        writing.arrived += data.len();
        writing.data.extend(&data[..data.len().min(wanted - writing.data.len())]);
        if writing.arrived < writing.command.length {
            self.writing = Some(writing);
            return;
        }
        let result = writing.target.and_then(|(at, _)| {
            // less than a whole sector is no use to a disk
            let whole = writing.data.len() / SECTOR * SECTOR;
            self.disk.write(at, &writing.data[..whole]).map(|()| whole).map_err(|_| WRITE_ERROR)
        });
        self.finish(&writing.command, result);
    }

    /// Tells how it went, and how much of the data was of use.
    fn finish(&mut self, command: &Command, result: Result<usize, Sense>) {
        let Some(host) = &self.host else { return };
        if let Err(sense) = result {
            self.sense = sense;
        }
        let missing = (command.length - result.unwrap_or(0).min(command.length)) as u32;
        host.send(self.to_computer, [b"USBS", &command.tag[..], &missing.to_le_bytes(), &[u8::from(result.is_err())]].concat());
    }

    /// Forgets a command that will not be finished.
    fn start_over(&mut self) {
        self.writing = None;
        if let Some(host) = &self.host {
            host.clear(self.to_computer);
        }
    }
}

impl<D: Disk> Function for Storage<D> {
    fn describe(&mut self, usb: &mut Layout) {
        // scsi, bulk only
        usb.interface(8, 6, 0x50);
        self.to_computer = usb.bulk_in();
        usb.bulk_out();
    }

    fn attached(&mut self, host: Host) {
        self.host = Some(host);
        self.ejected = false;
        self.start_over();
    }

    fn detached(&mut self) {
        self.host = None;
        self.start_over();
        let _ = self.disk.flush();
    }

    /// Linux resets devices without a word over USB/IP, but configures them again.
    fn configured(&mut self, _active: bool) {
        self.start_over();
    }

    fn control(&mut self, request: Control) {
        let setup = request.setup();
        match (setup.request_type, setup.request) {
            // the number of the last disk
            (0xa1, 0xfe) => request.reply([0]),
            // reset
            (0x21, 0xff) => {
                self.start_over();
                request.accept();
            }
            _ => request.stall(),
        }
    }

    fn received(&mut self, transfer: Received) {
        let data = transfer.data();
        if let Some(writing) = self.writing.take() {
            return self.arrived(writing, data);
        }
        // a computer reads how one command went before it sends the next
        let unread = self.host.as_ref().is_some_and(|host| host.queued(self.to_computer) > 0);
        let Some(command) = Command::parse(data).filter(|_| !unread) else { return transfer.stall() };
        if command.length > 0 && !command.to_computer {
            let target = self.target(&command.scsi);
            self.writing = Some(Writing { command, target, arrived: 0, data: Vec::new() });
            return;
        }
        let mut result = self.run(&command.scsi);
        if let Ok(data) = &mut result {
            data.truncate(command.length);
        }
        let status = result.as_ref().map(Vec::len).map_err(|sense| *sense);
        if let Some(host) = self.host.as_ref().filter(|_| command.length > 0) {
            match result {
                Ok(data) if !data.is_empty() => host.send(self.to_computer, data),
                _ => host.stall(self.to_computer),
            };
        }
        self.finish(&command, status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTORS: usize = 2048;

    fn disk() -> Storage<Vec<u8>> {
        Storage::new("virtual", "test disk", vec![0; SECTORS * SECTOR]).unwrap()
    }

    fn scsi(code: u8, sector: u32, count: u8) -> [u8; 16] {
        let mut scsi = [0; 16];
        scsi[0] = code;
        scsi[2..6].copy_from_slice(&sector.to_be_bytes());
        scsi[8] = count;
        scsi
    }

    /// Sends a write the way a computer does, with its data in pieces of `piece` bytes.
    fn write(disk: &mut Storage<Vec<u8>>, scsi: [u8; 16], data: &[u8], piece: usize) {
        let command = Command { tag: [1, 2, 3, 4], length: data.len(), to_computer: false, scsi };
        let target = disk.target(&scsi);
        disk.writing = Some(Writing { command, target, arrived: 0, data: Vec::new() });
        for part in data.chunks(piece) {
            let writing = disk.writing.take().unwrap();
            disk.arrived(writing, part);
        }
    }

    #[test]
    fn reports_its_size() {
        assert_eq!(disk().run(&scsi(0x25, 0, 0)).unwrap(), [0, 0, 7, 0xff, 0, 0, 2, 0]);
        assert!(Storage::new("", "", vec![0; SECTOR - 1]).is_err());
    }

    #[test]
    fn what_is_written_reads_back() {
        let data: Vec<u8> = (0..4 * SECTOR).map(|i| (i % 251) as u8).collect();
        for piece in [64, 1000, data.len()] {
            let mut disk = disk();
            write(&mut disk, scsi(0x2a, 1000, 4), &data, piece);
            assert_eq!(disk.run(&scsi(0x28, 1000, 4)).unwrap(), data);
            assert_eq!(disk.run(&scsi(0x28, 1004, 1)).unwrap(), [0; SECTOR]);
            assert!(disk.writing.is_none());
        }
    }

    #[test]
    fn more_data_than_the_command_is_for_is_ignored() {
        let mut disk = disk();
        write(&mut disk, scsi(0x2a, 10, 1), &[7; 3 * SECTOR], 700);
        assert_eq!(disk.run(&scsi(0x28, 10, 1)).unwrap(), [7; SECTOR]);
        assert_eq!(disk.run(&scsi(0x28, 11, 1)).unwrap(), [0; SECTOR]);
    }

    #[test]
    fn the_end_of_the_disk_is_the_end() {
        let mut disk = disk();
        let last = SECTORS as u32 - 1;
        assert!(disk.run(&scsi(0x28, last, 1)).is_ok());
        assert_eq!(disk.run(&scsi(0x28, last, 2)), Err(OUT_OF_RANGE));
        assert_eq!(disk.run(&scsi(0x28, u32::MAX, 1)), Err(OUT_OF_RANGE));
        assert_eq!(disk.target(&scsi(0x2a, last, 2)), Err(OUT_OF_RANGE));
        assert_eq!(disk.run(&scsi(0xff, 0, 0)), Err(UNKNOWN_COMMAND));
    }

    #[test]
    fn an_ejected_disk_can_be_loaded_again() {
        let mut disk = disk();
        let mut load = scsi(0x1b, 0, 0);
        load[4] = 2;
        disk.run(&load).unwrap();
        assert_eq!(disk.run(&scsi(0x00, 0, 0)), Err(NO_MEDIUM));
        assert_eq!(disk.run(&scsi(0x28, 0, 1)), Err(NO_MEDIUM));
        load[4] = 3;
        disk.run(&load).unwrap();
        assert!(disk.run(&scsi(0x00, 0, 0)).is_ok());
    }

    #[test]
    fn a_read_only_disk_is_not_written_to() {
        let mut disk = disk().read_only();
        write(&mut disk, scsi(0x2a, 0, 1), &[7; SECTOR], 64);
        assert_eq!(disk.run(&scsi(0x28, 0, 1)).unwrap(), [0; SECTOR]);
        assert_eq!(disk.run(&scsi(0x1a, 0, 0)).unwrap()[2], 0x80);
    }
}
