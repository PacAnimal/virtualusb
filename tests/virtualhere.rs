//! Plays the client's side of the conversation, with messages laid out as recorded from the real one.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::{Event, IN, OUT, SOUND_IN, SOUND_OUT, gadget, host, received};
use virtualusb::{Device, Function, Handle, Host, Layout, Server};

const ADDRESS: u32 = 11;

fn start() -> (SocketAddr, mpsc::Receiver<Event>) {
    let (at, events, _) = start_with_handle();
    (at, events)
}

fn start_with_handle() -> (SocketAddr, mpsc::Receiver<Event>, Handle) {
    common::start(Server::bind("test", "127.0.0.1:0").unwrap())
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
        let head = [0, body.len() as u32].map(u32::to_le_bytes).concat();
        self.0.write_all(&[head, body].concat()).unwrap();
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

    /// Packets of these sizes. The data starts with the total, start frame and number of errors.
    fn isochronous(&mut self, tag: u32, endpoint: u8, sizes: &[u32], data: &[u8]) {
        let total: u32 = sizes.iter().sum();
        let mut payload = [&[endpoint, 0, 0, 0, 0][..], &total.to_le_bytes(), &[0; 4], &(sizes.len() as u32).to_le_bytes()].concat();
        sizes.iter().for_each(|size| payload.extend([&size.to_le_bytes()[..], &[0; 8]].concat()));
        payload.extend(data);
        self.send(0x4d, tag, ADDRESS, &payload);
    }

    fn read(&mut self, tag: u32, length: u32) {
        self.transfer(tag, IN, length, &[]);
    }

    fn transfer(&mut self, tag: u32, endpoint: u8, length: u32, data: &[u8]) {
        let head = [&[endpoint, 0, 0, 0, 0, 1, 0, 0, 0], &length.to_le_bytes()[..], data].concat();
        self.send(0x12, tag, ADDRESS, &head);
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
    assert_eq!(list[221..226], [1, 2, 3, 0, 0]);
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
    // a configuration, its association, three interface settings and four endpoints
    assert_eq!(bound.payload[23..28], [9, 2, 9 + 8 + 3 * 9 + 4 * 7, 0, 2]);
    assert_eq!(bound.payload[32..40], [8, 11, 0, 2, 3, 0, 0, 0]);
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
    assert!(matches!(common::next(&events), Event::Detached));
    assert!(!old.send(IN, [1]));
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
    assert_eq!(device.payload[16..], [18, 1, 0, 2, 0xef, 2, 1, 64]);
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
    client.transfer(1, OUT, 3, &[1, 2, 3]);
    let arrived = received(&events);
    assert_eq!((arrived.endpoint(), arrived.data()), (OUT, &[1, 2, 3][..]));
    arrived.accept();
    let written = client.next(0x13);
    assert_eq!((written.kind, written.tag, written.payload), (0x13, 1, vec![3, 0, 0, 0]));

    // a read before the data, a transfer larger than one read, and one kept until it is read
    client.read(2, 4);
    client.read(3, 4);
    assert!(host.send(IN, [1, 2, 3, 4, 5]));
    assert!(host.send(IN, [6]));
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
    host.stall(IN);
    host.send(IN, [1]);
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
    host.send(IN, [1, 2]);
    host.send(IN, [3]);
    client.read(1, 1);
    client.next(0x13);
    // the first is only half read
    assert_eq!(host.queued(IN), 2);
    host.clear(IN);
    assert_eq!(host.queued(IN), 0);
    host.send(IN, [4]);
    client.read(2, 1);
    assert_eq!(client.next(0x13).payload, [1, 0, 0, 0, 4]);
}

#[test]
fn abort_and_unbind_end_waiting_reads() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    client.read(1, 2);
    client.send(0x1e, 9, ADDRESS, &u32::from(IN).to_le_bytes());
    let aborted = client.next(0x13);
    assert_eq!((aborted.tag, aborted.payload), (1, vec![0xfe, 0xff, 0xff, 0xff, 0, 0]));
    assert_eq!(client.next(0x1f).tag, 9);

    client.read(2, 2);
    client.send(0x23, 0, ADDRESS, &[]);
    assert_eq!(client.next(0x13).status(), -108);
    assert_eq!(client.next(0x07).payload, [1, 0, 0, 0]);
    assert_eq!(client.next(0x10).payload[136], 1);
    assert!(!host(&events).send(IN, [1]));
}

#[test]
fn reset_starts_the_device_over() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    let old = host(&events);
    client.send(0x16, 4, ADDRESS, &[]);
    assert_eq!(client.next(0x17).status(), 0);
    assert!(!old.send(IN, [1]));
    assert!(host(&events).send(IN, [1]));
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

fn numbers(bytes: &[u8]) -> Vec<i32> {
    bytes.as_chunks::<4>().0.iter().map(|b| i32::from_le_bytes(*b)).collect()
}

#[test]
fn a_slow_answer_holds_up_nothing_else() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    let host = host(&events);
    client.send(0x0d, 5, ADDRESS, &[&[0; 8][..], &[0xa1, 4, 0, 0, 0, 0, 2, 0]].concat());
    client.transfer(6, OUT, 1, &[1]);
    let Event::Control(request) = common::next(&events) else { panic!("no request") };
    let slow = received(&events);
    host.send(IN, [3]);
    client.read(7, 1);
    assert_eq!(client.next(0x13).tag, 7);
    slow.accept();
    assert_eq!(client.next(0x13).tag, 6);
    // cut to the length asked for
    request.reply([1, 2, 3]);
    let reply = client.next(0x0e);
    assert_eq!((reply.tag, &reply.payload[8..]), (5, &[0, 0, 0, 0, 2, 0, 0, 0, 1, 2][..]));
}

#[test]
fn data_can_be_refused() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    client.transfer(1, OUT, 1, &[1]);
    received(&events).stall();
    assert_eq!(client.next(0x13).status(), -32);
    // no such endpoint
    client.transfer(2, 0x09, 1, &[1]);
    assert_eq!(client.next(0x13).status(), -22);
}

#[test]
fn an_answer_that_comes_too_late_is_dropped() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    client.transfer(1, OUT, 1, &[1]);
    let late = received(&events);
    client.send(0x1e, 2, ADDRESS, &u32::from(OUT).to_le_bytes());
    assert_eq!(client.next(0x13).status(), -2);
    client.next(0x1f);
    late.accept();
    client.transfer(3, OUT, 1, &[2]);
    received(&events).accept();
    assert_eq!(client.next(0x13).tag, 3);
}

#[test]
fn settings_are_chosen_and_remembered() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    let host = host(&events);
    client.control([0x00, 9, 1, 0, 0, 0, 0, 0], &[]);
    assert!(matches!(common::next(&events), Event::Configured(true)));
    host.send(SOUND_IN, [1]);
    client.control([0x01, 11, 1, 0, 1, 0, 0, 0], &[]);
    assert!(matches!(common::next(&events), Event::Alternate(1, 1)));
    // that was for the old setting
    assert_eq!(host.queued(SOUND_IN), 0);
    assert_eq!(client.control([0x81, 10, 0, 0, 1, 0, 1, 0], &[]).payload[16..], [1]);
    // there is no setting 2, no configuration 2 and no interface 2
    for setup in [[0x01, 11, 2, 0, 1, 0, 0, 0], [0x00, 9, 2, 0, 0, 0, 0, 0], [0x01, 11, 0, 0, 2, 0, 0, 0]] {
        assert_eq!(client.control(setup, &[]).payload[8..12], (-32i32).to_le_bytes());
    }
    client.control([0x00, 9, 1, 0, 0, 0, 0, 0], &[]);
    assert!(matches!(common::next(&events), Event::Alternate(1, 0)));
    assert_eq!(client.control([0x81, 10, 0, 0, 1, 0, 1, 0], &[]).payload[16..], [0]);
}

#[test]
fn isochronous_reads_are_packed() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    let host = host(&events);
    // the second is too long, and there is no fourth
    for packet in [&[1, 2, 3][..], &[4; 9], &[5]] {
        assert!(host.send(SOUND_IN, packet));
    }
    client.isochronous(1, SOUND_IN, &[8; 4], &[]);
    let reply = client.next(0x4c);
    let head = numbers(&reply.payload[..12 + 4 * 12]);
    assert_eq!((head[0], head[2]), (12, 1));
    assert_eq!(head[3..], [8, 3, 0, 8, 8, -75, 8, 1, 0, 8, 0, 0]);
    assert_eq!(reply.payload[60..], [1, 2, 3, 4, 4, 4, 4, 4, 4, 4, 4, 5]);
}

#[test]
fn isochronous_transfers_keep_time() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    host(&events);
    let start = Instant::now();
    for tag in 1..=5 {
        client.isochronous(tag, SOUND_OUT, &[2; 20], &[tag as u8; 40]);
    }
    for tag in 1..=5 {
        let reply = client.next(0x25);
        assert_eq!((reply.tag, reply.status(), reply.payload.len()), (tag, 40, 12 + 20 * 12));
        for _ in 0..20 {
            assert_eq!(received(&events).data(), [tag as u8; 2]);
        }
    }
    let taken = start.elapsed();
    assert!(taken >= Duration::from_millis(100), "{taken:?}");
}

#[test]
fn isochronous_transfers_can_be_cancelled_and_are_checked() {
    let (at, _events) = start();
    let mut client = Client::connect(at);
    client.bind();
    client.isochronous(1, SOUND_IN, &[8; 128], &[]);
    client.isochronous(2, SOUND_IN, &[8; 128], &[]);
    client.send(0x1e, 9, ADDRESS, &u32::from(SOUND_IN).to_le_bytes());
    for tag in [1, 2] {
        let reply = client.next(0x25);
        assert_eq!((reply.tag, reply.status(), reply.payload.len()), (tag, -2, 12 + 128 * 12 + 128 * 8));
        assert_eq!(numbers(&reply.payload[12..24]), [8, 0, -18]);
    }
    client.next(0x1f);
    // too many packets, less data than promised, and the wrong kind of endpoint
    client.isochronous(3, SOUND_IN, &[8; 129], &[]);
    assert_eq!(client.next(0x25).status(), -22);
    client.isochronous(4, SOUND_OUT, &[8; 2], &[0; 15]);
    assert_eq!(client.next(0x25).status(), -22);
    client.isochronous(5, IN, &[8], &[]);
    assert_eq!(client.next(0x25).status(), -22);
}

#[test]
fn devices_come_and_go() {
    let (at, events, handle) = start_with_handle();
    let mut client = Client::connect(at);
    let (device, more) = gadget();
    let plug = handle.plug(device).unwrap();
    assert_eq!(plug.address(), 12);
    let listing = client.next(0x10).payload;
    assert_eq!((listing[132], listing[136]), (12, 1));

    client.bind();
    host(&events);
    client.send(0x19, 0, 12, &[]);
    client.next(0x27);
    client.next(0x10);
    let old = host(&more);
    assert!(plug.is_in_use());
    client.send(0x12, 1, 12, &[&[IN, 0, 0, 0, 0, 3, 0, 0, 0][..], &1u32.to_le_bytes()].concat());
    // to be sure that it has arrived
    client.send(0x0a, 0, 0, &[]);
    client.next(0x0b);
    assert!(plug.unplug() && !plug.unplug() && !plug.is_in_use());
    assert_eq!(client.next(0x13).status(), -108);
    let released = client.next(0x07);
    assert_eq!((released.address, released.status()), (12, 1));
    let listing = client.next(0x10).payload;
    assert_eq!((listing[132], listing[136]), (12, 0));
    assert!(!old.send(IN, [1]));
    assert!(matches!(common::next(&more), Event::Detached));
    assert!(matches!(common::next(&more), Event::Dropped));
    // the other one has noticed nothing
    assert_eq!(client.control([0xa1, 1, 0, 0, 0, 0, 3, 0], &[]).payload[16..], [7, 8, 9]);
    let (device, _) = gadget();
    assert_eq!(handle.plug(device).unwrap().address(), 13);
}

#[test]
fn a_device_that_panics_is_unplugged() {
    let (at, events, handle) = start_with_handle();
    let (device, _more) = gadget();
    handle.plug(device).unwrap();
    let mut client = Client::connect(at);
    client.bind();
    host(&events);
    client.send(0x0d, 5, ADDRESS, &[&[0; 8][..], &[0x21, 5, 0, 0, 0, 0, 0, 0]].concat());
    assert_eq!(client.next(0x0e).payload[8..12], (-32i32).to_le_bytes());
    assert_eq!(client.next(0x07).address, ADDRESS);
    assert_eq!(client.next(0x10).payload[136], 0);
    assert!(matches!(common::next(&events), Event::Dropped));
    // only the other is left
    client.send(0x09, 0, 0, &[]);
    assert_eq!(client.next(0x10).payload[132], 12);
    client.send(0x19, 0, 12, &[]);
    assert_eq!(client.next(0x27).status(), 1);
}

#[test]
fn a_stopped_server_lets_go_of_everything() {
    let (device, events) = gadget();
    let server = Server::bind("test", "127.0.0.1:0").unwrap().plug(device).unwrap();
    let (at, handle) = (server.local_addr().unwrap(), server.handle());
    let running = std::thread::spawn(|| server.run());
    let mut client = Client::connect(at);
    client.bind();
    host(&events);
    handle.stop();
    running.join().unwrap().unwrap();
    assert!(matches!(common::next(&events), Event::Detached));
    assert!(matches!(common::next(&events), Event::Dropped));
    assert!(TcpStream::connect(at).is_err());
    assert!(handle.plug(gadget().0).is_err());
}

#[test]
fn a_message_shorter_than_a_message_can_be_ends_the_connection() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    host(&events);
    // says that it unpacks to 33 bytes, and has 3
    let packed = lz4_flex::block::compress(&[1, 2, 3]);
    client.0.write_all(&[&(packed.len() as u32).to_le_bytes()[..], &33u32.to_le_bytes(), &packed].concat()).unwrap();
    assert!(!matches!(client.0.read(&mut [0; 1]), Ok(1..)));
    assert!(matches!(common::next(&events), Event::Detached));
    Client::connect(at).bind();
}

#[test]
fn a_reset_can_keep_the_settings() {
    let (at, events) = start();
    let mut client = Client::connect(at);
    client.bind();
    client.control([0x00, 9, 1, 0, 0, 0, 0, 0], &[]);
    client.control([0x01, 11, 1, 0, 1, 0, 0, 0], &[]);
    client.control([0x02, 1, 0, 0, IN, 0, 0, 0], &[]);
    client.send(0x33, 4, ADDRESS, &[]);
    assert_eq!(client.next(0x17).status(), 0);
    for _ in 0..2 {
        host(&events);
        assert!(matches!(common::next(&events), Event::Configured(true)));
        assert!(matches!(common::next(&events), Event::Alternate(1, 1)));
        if let Ok(event) = events.recv_timeout(Duration::from_millis(100)) {
            assert!(matches!(event, Event::Cleared(IN)));
        }
    }
    assert_eq!(client.control([0x81, 10, 0, 0, 1, 0, 1, 0], &[]).payload[16..], [1]);
}

/// Hangs when it is attached, until the test is done with it.
struct Hanging(mpsc::Receiver<()>);

impl Function for Hanging {
    fn describe(&mut self, usb: &mut Layout) {
        usb.interface(0xff, 0, 0);
    }

    fn attached(&mut self, _host: Host) {
        let _ = self.0.recv();
    }
}

#[test]
fn a_reset_that_is_not_done_is_not_said_to_be() {
    let (go_on, wait) = mpsc::channel();
    let server = Server::bind("test", "127.0.0.1:0").unwrap();
    let server = server.plug(Device::new(0x1209, 2, [""; 3]).function(Hanging(wait))).unwrap();
    let at = server.local_addr().unwrap();
    std::thread::spawn(|| server.run());
    let mut client = Client::connect(at);
    client.bind();
    let mut reset = || {
        client.send(0x16, 4, ADDRESS, &[]);
        client.next(0x17).status()
    };
    // no computer does this
    let done = std::iter::repeat_with(&mut reset).take(5000).take_while(|status| *status == 0).count();
    assert!((4000..5000).contains(&done), "{done}");
    assert_eq!(reset(), -12);
    drop(go_on);
    let end = Instant::now() + Duration::from_secs(10);
    while reset() != 0 {
        assert!(Instant::now() < end);
    }
}
