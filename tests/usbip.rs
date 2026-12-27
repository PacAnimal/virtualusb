//! Plays Linux's side of USB/IP.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use common::{Event, IN, OUT, SOUND_IN, SOUND_OUT, host, received};
use virtualusb::Server;

fn start() -> (SocketAddr, std::sync::mpsc::Receiver<Event>, virtualusb::Handle) {
    common::start(Server::bind_usbip("127.0.0.1:0").unwrap())
}

struct Linux(TcpStream);

impl Linux {
    fn connect(at: SocketAddr) -> Self {
        let stream = TcpStream::connect(at).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Self(stream)
    }

    fn import(at: SocketAddr, id: &str) -> Result<Self, Vec<u8>> {
        let mut linux = Self::connect(at);
        let mut name = id.as_bytes().to_vec();
        name.resize(32, 0);
        linux.0.write_all(&[&[1, 0x11, 0x80, 3, 0, 0, 0, 0][..], &name].concat()).unwrap();
        let head = linux.read(8);
        assert_eq!(head[..4], [1, 0x11, 0, 3]);
        if head[4..] != [0; 4] {
            return Err(head);
        }
        let device = linux.read(312);
        assert!(device[256..].starts_with(id.as_bytes()));
        assert_eq!(device[288..], [0, 0, 0, 1, 0, 0, 0, 11, 0, 0, 0, 2, 0x12, 0x09, 0, 2, 1, 0, 0xef, 2, 1, 1, 1, 2]);
        Ok(linux)
    }

    fn read(&mut self, length: usize) -> Vec<u8> {
        let mut out = vec![0; length];
        self.0.read_exact(&mut out).unwrap();
        out
    }

    fn send(&mut self, words: [u32; 10], setup: [u8; 8], rest: &[u8]) {
        let head: Vec<u8> = words.iter().flat_map(|n| n.to_be_bytes()).collect();
        self.0.write_all(&[&head[..], &setup, rest].concat()).unwrap();
    }

    fn submit(&mut self, number: u32, endpoint: u8, length: u32, data: &[u8]) {
        self.send([1, number, 0x1_000b, u32::from(endpoint >> 7), u32::from(endpoint & 15), 0, length, 0, u32::MAX, 0], [0; 8], data);
    }

    fn control(&mut self, number: u32, setup: [u8; 8], data: &[u8]) {
        let length = u16::from_le_bytes([setup[6], setup[7]]).into();
        self.send([1, number, 0x1_000b, u32::from(setup[0] >> 7), 0, 0, length, 0, u32::MAX, 0], setup, data);
    }

    fn unlink(&mut self, number: u32, which: u32) {
        self.send([2, number, 0x1_000b, 0, 0, which, 0, 0, 0, 0], [0; 8], &[]);
    }

    /// `spots` are where in the data each packet is, and its size.
    fn isochronous(&mut self, number: u32, endpoint: u8, length: u32, spots: &[(u32, u32)], data: &[u8]) {
        let mut rest = data.to_vec();
        spots.iter().for_each(|(offset, size)| rest.extend([*offset, *size, 0, 0].iter().flat_map(|n| n.to_be_bytes())));
        let words = [1, number, 0x1_000b, u32::from(endpoint >> 7), u32::from(endpoint & 15), 2, length, 0, spots.len() as u32, 1];
        self.send(words, [0; 8], &rest);
    }

    /// Kind, number, status and size of the next answer, with the rest of its numbers.
    fn answer(&mut self) -> ([i32; 4], Vec<i32>) {
        let head = self.read(48);
        let n = numbers(&head);
        ([n[0], n[1], n[5], n[6]], n[7..].to_vec())
    }
}

fn numbers(bytes: &[u8]) -> Vec<i32> {
    bytes.as_chunks::<4>().0.iter().map(|b| i32::from_be_bytes(*b)).collect()
}

#[test]
fn lists_its_devices() {
    let (at, _events, _) = start();
    let mut linux = Linux::connect(at);
    linux.0.write_all(&[1, 0x11, 0x80, 5, 0, 0, 0, 0]).unwrap();
    assert_eq!(linux.read(12), [1, 0x11, 0, 5, 0, 0, 0, 0, 0, 0, 0, 1]);
    let device = linux.read(312);
    assert_eq!(device[256..261], *b"1-11\0");
    assert_eq!(linux.read(8), [3, 0, 0, 0, 0xff, 0, 0, 0]);
    assert_eq!(linux.0.read(&mut [0]).unwrap(), 0);
}

#[test]
fn one_computer_at_a_time() {
    let (at, events, _) = start();
    assert!(Linux::import(at, "1-12").is_err());
    let linux = Linux::import(at, "1-11").unwrap();
    host(&events);
    assert!(Linux::import(at, "1-11").is_err());
    drop(linux);
    assert!(matches!(common::next(&events), Event::Detached));
    Linux::import(at, "1-11").unwrap();
}

#[test]
fn transfers_go_both_ways() {
    let (at, events, _) = start();
    let mut linux = Linux::import(at, "1-11").unwrap();
    let host = host(&events);
    linux.control(1, [0x80, 6, 0, 1, 0, 0, 64, 0], &[]);
    assert_eq!(linux.answer().0, [3, 1, 0, 18]);
    assert_eq!(linux.read(18)[..2], [18, 1]);
    linux.control(2, [0x21, 2, 0, 0, 0, 0, 2, 0], &[1, 2]);
    assert_eq!(linux.answer().0, [3, 2, 0, 2]);
    linux.control(3, [0x21, 3, 0, 0, 0, 0, 0, 0], &[]);
    assert_eq!(linux.answer().0, [3, 3, -32, 0]);
    linux.submit(4, OUT, 3, &[1, 2, 3]);
    assert_eq!(received(&events).data(), [1, 2, 3]);
    assert_eq!(linux.answer().0, [3, 4, 0, 3]);
    linux.submit(5, IN, 64, &[]);
    host.send(IN, [4, 5]);
    assert_eq!(linux.answer().0, [3, 5, 0, 2]);
    assert_eq!(linux.read(2), [4, 5]);
}

#[test]
fn data_waits_for_the_data_before_it() {
    let (at, events, _) = start();
    let mut linux = Linux::import(at, "1-11").unwrap();
    for n in 1..=3 {
        linux.submit(n, OUT, 1, &[n as u8]);
    }
    let first = received(&events);
    // the endpoint waits, and nothing else does
    linux.control(9, [0xa1, 1, 0, 0, 0, 0, 0, 0], &[]);
    assert_eq!(linux.answer().0[1], 9);
    assert!(events.recv_timeout(Duration::from_millis(100)).is_err());
    // one that is cancelled is never seen
    linux.unlink(4, 2);
    assert_eq!(linux.answer().0[..3], [4, 4, -104]);
    first.accept();
    assert_eq!(linux.answer().0[1], 1);
    assert_eq!(received(&events).data(), [3]);
}

#[test]
fn there_is_a_limit_to_what_can_wait() {
    let (at, _events, _) = start();
    let mut linux = Linux::import(at, "1-11").unwrap();
    // eight of the largest, and one more
    for n in 1..=9 {
        linux.submit(n, IN, 16 << 20, &[]);
    }
    assert_eq!(linux.answer().0, [3, 9, -12, 0]);
}

#[test]
fn a_cancelled_transfer_gets_one_answer() {
    let (at, events, _) = start();
    let mut linux = Linux::import(at, "1-11").unwrap();
    let host = host(&events);
    linux.submit(1, IN, 64, &[]);
    linux.submit(2, IN, 64, &[]);
    linux.unlink(3, 1);
    assert_eq!(linux.answer().0[..3], [4, 3, -104]);
    host.send(IN, [9]);
    assert_eq!(linux.answer().0, [3, 2, 0, 1]);
    assert_eq!(linux.read(1), [9]);
    // too late
    linux.unlink(4, 2);
    assert_eq!(linux.answer().0[..3], [4, 4, 0]);
}

#[test]
fn isochronous_transfers_keep_their_packets_apart() {
    let (at, events, _) = start();
    let mut linux = Linux::import(at, "1-11").unwrap();
    let host = host(&events);
    host.send(SOUND_IN, [1, 2]);
    host.send(SOUND_IN, [3]);
    linux.isochronous(1, SOUND_IN, 24, &[(0, 8), (8, 8), (16, 8)], &[]);
    let (head, more) = linux.answer();
    assert_eq!((head, more[1], more[2]), ([3, 1, 0, 3], 3, 0));
    assert_eq!(linux.read(3), [1, 2, 3]);
    assert_eq!(numbers(&linux.read(48)), [0, 8, 2, 0, 8, 8, 1, 0, 16, 8, 0, 0]);

    let start = Instant::now();
    linux.isochronous(2, SOUND_OUT, 6, &[(4, 2), (0, 3)], &[1, 2, 3, 0, 4, 5]);
    assert_eq!(linux.answer().0, [3, 2, 0, 5]);
    assert_eq!(numbers(&linux.read(32)), [4, 2, 2, 0, 0, 3, 3, 0]);
    assert!(start.elapsed() >= Duration::from_millis(2));
    assert_eq!(received(&events).data(), [4, 5]);
    assert_eq!(received(&events).data(), [1, 2, 3]);
}

#[test]
fn nonsense_ends_the_connection() {
    let (at, events, _) = start();
    for bad in [
        &|linux: &mut Linux| linux.isochronous(1, SOUND_IN, 8, &[(4, 8)], &[]),
        &|linux: &mut Linux| linux.isochronous(1, SOUND_IN, 8, &[(0, 8), (0, 8)], &[]),
        &|linux: &mut Linux| linux.submit(1, IN, 1 << 30, &[]),
        &|linux: &mut Linux| linux.send([7; 10], [0; 8], &[]),
    ] as [&dyn Fn(&mut Linux); 4]
    {
        let mut linux = Linux::import(at, "1-11").unwrap();
        bad(&mut linux);
        assert!(!matches!(linux.0.read(&mut [0]), Ok(1..)));
        host(&events);
        assert!(matches!(common::next(&events), Event::Detached));
    }
}

#[test]
fn unplugging_ends_the_connection() {
    let server = Server::bind_usbip("127.0.0.1:0").unwrap();
    let (at, handle) = (server.local_addr().unwrap(), server.handle());
    std::thread::spawn(|| server.run());
    let (device, events) = common::gadget();
    let plug = handle.plug(device).unwrap();
    let mut linux = Linux::import(at, "1-11").unwrap();
    host(&events);
    assert!(plug.unplug());
    assert!(!matches!(linux.0.read(&mut [0]), Ok(1..)));
    assert!(matches!(common::next(&events), Event::Detached));
    assert!(Linux::import(at, "1-11").is_err());
}
