//! Plays the client's side of the conversation, with messages laid out as recorded from the real one.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use virtualusb::{Descriptors, Device, Host, Server, Setup, Stall};

const ADDRESS: u32 = 11;
const HID_REPORT: [u8; 3] = [0x06, 0x00, 0xff];

enum Event {
    Attached(Host),
    Detached,
    Received(u8, Vec<u8>),
}

struct Echo {
    descriptors: Descriptors,
    events: mpsc::Sender<Event>,
}

impl Device for Echo {
    fn descriptors(&self) -> &Descriptors {
        &self.descriptors
    }

    fn attached(&mut self, host: Host) {
        self.events.send(Event::Attached(host)).unwrap();
    }

    fn detached(&mut self) {
        self.events.send(Event::Detached).unwrap();
    }

    fn control(&mut self, setup: Setup, data: &[u8]) -> Result<Vec<u8>, Stall> {
        match setup.request {
            1 => Ok(vec![7, 8, 9]),
            2 if data == [1, 2] => Ok(Vec::new()),
            _ => Err(Stall),
        }
    }

    fn received(&mut self, endpoint: u8, data: &[u8]) {
        self.events.send(Event::Received(endpoint, data.to_vec())).unwrap();
    }
}

fn start() -> (SocketAddr, mpsc::Receiver<Event>) {
    let (events, received) = mpsc::channel();
    let interfaces = [9, 4, 0, 0, 2, 3, 0, 0, 0, 7, 5, 0x81, 3, 64, 0, 4, 7, 5, 0x02, 3, 64, 0, 4];
    let mut descriptors = Descriptors::new(0x1209, 0x0002, ["Maker", "Gadget", "SERIAL001"], &interfaces);
    descriptors.class.push((0x2200, 0, HID_REPORT.to_vec()));
    let server = Server::bind("test", "127.0.0.1:0").unwrap().plug(Echo { descriptors, events });
    let address = server.local_addr().unwrap();
    thread::spawn(|| server.run());
    (address, received)
}

struct Client(TcpStream);

struct Reply {
    kind: u8,
    tag: u32,
    address: u32,
    payload: Vec<u8>,
}

impl Reply {
    fn status(&self) -> i32 {
        i32::from_le_bytes(self.payload[..4].try_into().unwrap())
    }
}

impl Client {
    fn connect(at: SocketAddr) -> Self {
        let stream = TcpStream::connect(at).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut client = Self(stream);
        let mut hello = [0; 132];
        hello[..4].copy_from_slice(b"user");
        hello[64..72].copy_from_slice(b"computer");
        client.send(0x00, 0, 0, &hello);
        assert_eq!(client.next(0x01).payload.len(), 724);
        client
    }

    fn body(kind: u8, tag: u32, address: u32, payload: &[u8]) -> Vec<u8> {
        let mut body = vec![kind];
        body.extend([0; 16]);
        body.extend(tag.to_le_bytes());
        body.extend([0; 4]);
        body.extend(address.to_le_bytes());
        body.extend((payload.len() as u32).to_le_bytes());
        body.extend(payload);
        body
    }

    fn send(&mut self, kind: u8, tag: u32, address: u32, payload: &[u8]) {
        let body = Self::body(kind, tag, address, payload);
        self.0.write_all(&0u32.to_le_bytes()).unwrap();
        self.0.write_all(&(body.len() as u32).to_le_bytes()).unwrap();
        self.0.write_all(&body).unwrap();
    }

    /// The next message, which must be of this kind. Keepalives are skipped.
    fn next(&mut self, kind: u8) -> Reply {
        loop {
            let mut prefix = [0; 8];
            self.0.read_exact(&mut prefix).unwrap();
            assert_eq!(prefix[..4], [0; 4]);
            let mut body = vec![0; u32::from_le_bytes(prefix[4..].try_into().unwrap()) as usize];
            self.0.read_exact(&mut body).unwrap();
            let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
            if body[0] == 0x0c {
                continue;
            }
            assert_eq!(body[0], kind);
            return Reply { kind: body[0], tag: word(17), address: word(25), payload: body[33..].to_vec() };
        }
    }

    fn bind(&mut self) {
        self.send(0x19, 0, ADDRESS, &[]);
        assert_eq!(self.next(0x27).status(), 1);
        assert_eq!(self.next(0x10).payload[136], 3);
    }

    fn control(&mut self, setup: [u8; 8], data: &[u8]) -> Reply {
        self.send(0x0d, 5, ADDRESS, &[&[0; 8], &setup[..], data].concat());
        let reply = self.next(0x0e);
        assert_eq!((reply.tag, reply.address, &reply.payload[..8]), (5, ADDRESS, &setup[..]));
        reply
    }

    fn read(&mut self, tag: u32, length: u32) {
        self.transfer(tag, 0x81, length, &[]);
    }

    fn transfer(&mut self, tag: u32, endpoint: u8, length: u32, data: &[u8]) {
        let head = [&[endpoint, 0, 0, 0, 0, 1, 0, 0, 0], &length.to_le_bytes()[..], data].concat();
        self.send(0x12, tag, ADDRESS, &head);
    }
}

fn host(events: &mpsc::Receiver<Event>) -> Host {
    match events.recv().unwrap() {
        Event::Attached(host) => host,
        _ => panic!("not attached"),
    }
}

#[test]
fn lists_the_device() {
    let (at, _events) = start();
    let mut client = Client::connect(at);
    client.send(0x09, 0, 0, &[]);
    let list = client.next(0x10).payload;
    assert_eq!(list.len(), 571);
    assert_eq!(list[..9], *b"\x09\x12\x02\x00Maker");
    assert_eq!(list[68..74], *b"Gadget");
    assert_eq!((list[132], list[136]), (11, 1));
    assert_eq!(list[221..226], [1, 1, 3, 0, 0]);
    assert_eq!(list[306..315], *b"SERIAL001");
    client.send(0x0a, 0, 0, &[]);
    client.next(0x0b);
}

#[test]
fn binding_hands_over_the_descriptors() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.send(0x19, 0, ADDRESS, &[]);
    let bound = client.next(0x27);
    assert_eq!((bound.payload.len(), bound.status(), bound.payload[4]), (65878, 1, 1));
    assert_eq!(bound.payload[5..7], [18, 1]);
    assert_eq!(bound.payload[23..27], [9, 2, 32, 0]);
    host(&events);
}

#[test]
fn a_device_in_use_is_refused_until_it_is_released() {
    let (at, events) = start();
    let mut first = Client::connect(at);
    first.bind();
    let old = host(&events);
    let mut second = Client::connect(at);
    second.send(0x19, 0, ADDRESS, &[]);
    assert_eq!(second.next(0x27).status(), -1);
    second.read(1, 64);
    assert_eq!(second.next(0x13).status(), -19);

    drop(first);
    assert_eq!(second.next(0x10).payload[136], 1);
    assert!(matches!(events.recv().unwrap(), Event::Detached));
    assert!(!old.send(0x81, &[1]));
    second.bind();
}

#[test]
fn standard_requests_come_from_the_descriptors() {
    let (at, _events) = start();
    let mut client = Client::connect(at);
    client.bind();
    // cut to the length asked for
    let device = client.control([0x80, 6, 0, 1, 0, 0, 8, 0], &[]);
    assert_eq!(device.payload[8..16], [0, 0, 0, 0, 8, 0, 0, 0]);
    assert_eq!(device.payload[16..], [18, 1, 0, 2, 0, 0, 0, 64]);
    // padded when shorter, with the real length given
    let report = client.control([0x81, 6, 0, 0x22, 0, 0, 5, 0], &[]);
    assert_eq!(report.payload[12..], [3, 0, 0, 0, 0x06, 0x00, 0xff, 0, 0]);
    let serial = client.control([0x80, 6, 3, 3, 9, 4, 255, 0], &[]);
    assert_eq!(serial.payload[16..22], [20, 3, b'S', 0, b'E', 0]);
    client.control([0x00, 9, 1, 0, 0, 0, 0, 0], &[]);
    assert_eq!(client.control([0x80, 8, 0, 0, 0, 0, 1, 0], &[]).payload[16..], [1]);
    let missing = client.control([0x80, 6, 9, 3, 9, 4, 255, 0], &[]);
    assert_eq!(missing.payload[8..12], (-32i32).to_le_bytes());
}

#[test]
fn other_requests_go_to_the_device() {
    let (at, _events) = start();
    let mut client = Client::connect(at);
    client.bind();
    assert_eq!(client.control([0xa1, 1, 0, 0, 0, 0, 3, 0], &[]).payload[16..], [7, 8, 9]);
    assert_eq!(client.control([0x21, 2, 0, 0, 0, 0, 2, 0], &[1, 2]).payload[8..16], [0, 0, 0, 0, 2, 0, 0, 0]);
    assert_eq!(client.control([0x21, 3, 0, 0, 0, 0, 0, 0], &[]).payload[8..12], (-32i32).to_le_bytes());
}

#[test]
fn data_flows_both_ways() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    let host = host(&events);
    client.transfer(1, 0x02, 3, &[1, 2, 3]);
    let written = client.next(0x13);
    assert_eq!((written.kind, written.tag, written.payload), (0x13, 1, vec![3, 0, 0, 0]));
    assert!(matches!(events.recv().unwrap(), Event::Received(2, data) if data == [1, 2, 3]));

    // a read before the data, a transfer larger than one read, and one kept until it is read
    client.read(2, 4);
    client.read(3, 4);
    assert!(host.send(0x81, &[1, 2, 3, 4, 5]));
    assert!(host.send(0x81, &[6]));
    let replies = [client.next(0x13), client.next(0x13)];
    assert_eq!(replies.map(|r| (r.tag, r.payload)), [(2, vec![4, 0, 0, 0, 1, 2, 3, 4]), (3, vec![1, 0, 0, 0, 5, 0, 0, 0])]);
    client.read(4, 1);
    assert_eq!(client.next(0x13).payload, [1, 0, 0, 0, 6]);
}

#[test]
fn a_stall_fails_one_read() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    let host = host(&events);
    host.stall(0x81);
    host.send(0x81, &[1]);
    client.read(1, 1);
    client.read(2, 1);
    assert_eq!(client.next(0x13).payload, [0xe0, 0xff, 0xff, 0xff, 0]);
    assert_eq!(client.next(0x13).payload, [1, 0, 0, 0, 1]);
}

#[test]
fn unread_data_can_be_counted_and_dropped() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    let host = host(&events);
    host.send(0x81, &[1, 2]);
    host.send(0x81, &[3]);
    client.read(1, 1);
    client.next(0x13);
    // the first is only half read
    assert_eq!(host.queued(0x81), 2);
    host.clear(0x81);
    assert_eq!(host.queued(0x81), 0);
    host.send(0x81, &[4]);
    client.read(2, 1);
    assert_eq!(client.next(0x13).payload, [1, 0, 0, 0, 4]);
}

#[test]
fn abort_and_unbind_end_waiting_reads() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    client.read(1, 2);
    client.send(0x1e, 9, ADDRESS, &0x81u32.to_le_bytes());
    let aborted = client.next(0x13);
    assert_eq!((aborted.tag, aborted.payload), (1, vec![0xfe, 0xff, 0xff, 0xff, 0, 0]));
    assert_eq!(client.next(0x1f).tag, 9);

    client.read(2, 2);
    client.send(0x23, 0, ADDRESS, &[]);
    assert_eq!(client.next(0x13).status(), -108);
    assert_eq!(client.next(0x07).payload, [1, 0, 0, 0]);
    assert_eq!(client.next(0x10).payload[136], 1);
    assert!(!host(&events).send(0x81, &[1]));
}

#[test]
fn reset_starts_the_device_over() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    let old = host(&events);
    client.send(0x16, 4, ADDRESS, &[]);
    assert_eq!(client.next(0x17).status(), 0);
    assert!(!old.send(0x81, &[1]));
    assert!(host(&events).send(0x81, &[1]));
}

#[test]
fn compressed_messages_are_accepted() {
    let (at, _events) = start();
    let mut client = Client::connect(at);
    let body = Client::body(0x0a, 0, 0, &[]);
    let packed = lz4_flex::block::compress(&body);
    client.0.write_all(&(packed.len() as u32).to_le_bytes()).unwrap();
    client.0.write_all(&(body.len() as u32).to_le_bytes()).unwrap();
    client.0.write_all(&packed).unwrap();
    client.next(0x0b);
}

#[test]
fn garbage_drops_only_that_client() {
    let (at, _events) = start();
    let mut client = Client::connect(at);
    let mut bad = TcpStream::connect(at).unwrap();
    bad.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    bad.write_all(&[0xff; 64]).unwrap();
    // closed or reset, but not left open
    assert!(!matches!(bad.read(&mut [0; 1]), Ok(1..)));
    client.send(0x0a, 0, 0, &[]);
    client.next(0x0b);
}
