//! The protocol of the VirtualHere client, described in PROTOCOL.md.

mod wire;

use std::io::{self, BufReader};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use crate::MAX_TRANSFER;
use crate::function::Setup;
use crate::outbox::{CloseOnDrop, Outbox};
use crate::port::{Fault, Packets, Port, Stream};
use crate::server::{Hub, Protocol, lock};
use wire::{Fields, Message, kind, text};

/// The number of devices the server is licensed for. One means no licence, which the client accepts on port 7575 only.
/// Anything higher would claim a licence this server does not have.
const UNLICENSED: [u8; 2] = [1, 0];
const KEEPALIVE_EVERY: Duration = Duration::from_secs(4);
/// The client pings every 3 s, so a silent one is gone.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(20);

const BIND_OK: i32 = 1;
const BIND_ERROR: i32 = -1;
/// No such device, as a Linux errno value.
const ENODEV: i32 = -19;
const EOVERFLOW: i32 = -75;
/// A packet whose turn never came.
const EXDEV: i32 = -18;

const GONE: u8 = 0;
const IDLE: u8 = 1;
const IN_USE: u8 = 3;

const MAX_PACKETS: usize = 128;

pub(crate) struct VirtualHere {
    name: String,
    clients: Mutex<Vec<Arc<Client>>>,
}

impl VirtualHere {
    pub fn new(name: &str) -> Self {
        Self { name: name.into(), clients: Mutex::default() }
    }

    fn handle(&self, hub: &Hub, client: &Arc<Client>, message: Message) {
        match message.kind {
            kind::HELLO => {
                *lock(&client.user) = [text(&message.payload, 0, 64), text(&message.payload, 64, 64)];
                client.send(Message::new(kind::SERVER_INFO, 0, self.info(client)));
            }
            kind::LIST => {
                let clients = lock(&self.clients);
                for port in hub.ports() {
                    client.send(listing(&clients, &port, IDLE));
                }
            }
            kind::PING => client.send(Message::new(kind::PONG, 0, Vec::new())),
            kind::KEEPALIVE_ECHO => {}
            _ => match hub.port(message.address) {
                Some(port) => self.handle_device(client, &port, message),
                None => client.send_all(refusal(&message, ENODEV)),
            },
        }
    }

    fn handle_device(&self, client: &Arc<Client>, port: &Arc<Port>, message: Message) {
        match message.kind {
            // both with the clients locked, so that this cannot arrive after the news that the device is gone
            kind::BIND => {
                let clients = lock(&self.clients);
                let bound = port.attach(client.id);
                client.send(bind_result(port, if bound { BIND_OK } else { BIND_ERROR }));
                if bound {
                    tell_all(&clients, port, IDLE);
                }
            }
            kind::UNBIND => {
                let clients = lock(&self.clients);
                if port.detach(client.id) {
                    client.send(released(port));
                    tell_all(&clients, port, IDLE);
                }
            }
            _ if port.owner() != Some(client.id) => client.send_all(refusal(&message, ENODEV)),
            kind::CONTROL => control(client, port, message),
            kind::TRANSFER | kind::STREAM_TRANSFER => transfer(client, port, message),
            kind::ISOCHRONOUS | kind::OLD_ISOCHRONOUS => isochronous(client, port, message),
            kind::RESET | kind::RESET_AND_CONFIGURE => {
                let done = port.reset(message.kind == kind::RESET_AND_CONFIGURE);
                client.send_all(status(&message, done.err().map_or(0, Fault::errno)));
            }
            kind::ABORT | kind::ABORT_AND_RESET => {
                port.abort(message.u32(0).unwrap_or(0) as u8);
                client.send_all(status(&message, 0));
            }
            kind::CLEAR_HALT | kind::RESET_ENDPOINT => {
                let done = port.clear_halt(message.u32(0).unwrap_or(0) as u8);
                client.send_all(status(&message, done.err().map_or(0, Fault::errno)));
            }
            kind::PORT_STATUS => client.send(message.reply(kind::PORT_STATUS_DONE, port_status(port))),
            _ => client.send_all(status(&message, 0)),
        }
    }

    fn info(&self, client: &Client) -> Vec<u8> {
        Fields::new(0x2d4)
            .put(0, &[8])
            .text(1, 128, &self.name)
            .text(129, 37, &self.name)
            .put(166, &UNLICENSED)
            .put(168, &token(client.id))
            // the server version whose protocol this speaks
            .put(184, &[4, 8, 9])
            .text(188, 256, &self.name)
            .text(444, 256, "lo")
            .done()
    }

    fn converse(&self, hub: &Hub, id: u64, stream: &TcpStream) -> io::Result<()> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
        stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
        let client = Arc::new(Client { id, user: Mutex::default(), outbox: Outbox::default() });
        lock(&self.clients).push(client.clone());
        let _listed = Listed(self, id);
        thread::scope(|scope| {
            let outbox = &client.outbox;
            let _end = CloseOnDrop(outbox);
            let mut count = 0u32;
            let keepalive = move || {
                count = count.wrapping_add(1);
                Some(Message::new(kind::KEEPALIVE, 0, count.to_le_bytes().to_vec()).bytes())
            };
            thread::Builder::new().spawn_scoped(scope, move || outbox.write_to(stream, KEEPALIVE_EVERY, keepalive))?;
            let mut from = BufReader::new(stream);
            loop {
                self.handle(hub, &client, Message::read(&mut from)?);
                client.outbox.wait_for_room();
            }
        })
    }
}

impl Protocol for VirtualHere {
    fn serve(&self, hub: &Hub, id: u64, stream: &TcpStream) {
        // an error is the end of the connection, and nobody is left to tell
        let _ = self.converse(hub, id, stream);
    }

    fn changed(&self, port: &Port) {
        // with the clients locked, so that this cannot arrive after the news that the device is gone
        let clients = lock(&self.clients);
        if !port.is_unplugged() {
            tell_all(&clients, port, IDLE);
        }
    }

    fn removed(&self, _hub: &Hub, port: &Port, owner: Option<u64>) {
        let clients = lock(&self.clients);
        if let Some(client) = clients.iter().find(|client| Some(client.id) == owner) {
            client.send(released(port));
        }
        tell_all(&clients, port, GONE);
    }
}

fn tell_all(clients: &MutexGuard<'_, Vec<Arc<Client>>>, port: &Port, unused: u8) {
    let listing = listing(clients, port, unused);
    clients.iter().for_each(|client| client.send(listing.clone()));
}

/// Strikes a client off the list when its connection is over, however that comes about.
struct Listed<'a>(&'a VirtualHere, u64);

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        lock(&self.0.clients).retain(|client| client.id != self.1);
    }
}

/// The device as the client lists it.
fn listing(clients: &[Arc<Client>], port: &Port, unused: u8) -> Message {
    let d = &port.descriptors;
    let mut fields = Fields::new(0x23b)
        .put(0, &d.device[8..12])
        .text(4, 64, d.manufacturer())
        .text(68, 64, d.product())
        .put(132, &port.address.to_le_bytes())
        .put(136, &[unused])
        .put(221, &[d.device[17], d.configuration[4]])
        .put(223, &d.interface_classes().next().unwrap_or_default())
        .text(306, 128, d.serial())
        .put(499, &[1, 1]);
    if let Some(owner) = port.owner() {
        let [user, computer] = clients.iter().find(|c| c.id == owner).map(|c| lock(&c.user).clone()).unwrap_or_default();
        fields = fields.put(136, &[IN_USE]).put(137, &token(owner)).text(226, 64, &user).text(434, 64, &computer);
    }
    Message::new(kind::DEVICE, 0, fields.done())
}

/// Identifies a connection, so the client can tell its own devices from those others are using.
fn token(client: u64) -> [u8; 16] {
    (u128::from(client) << 64 | 0x7669_7274_7561_6c75).to_le_bytes()
}

fn released(port: &Port) -> Message {
    Message::new(kind::UNBOUND, port.address, 1u32.to_le_bytes().to_vec())
}

fn control(client: &Arc<Client>, port: &Arc<Port>, message: Message) {
    let Some(bytes) = message.payload.get(8..16).and_then(|b| <[u8; 8]>::try_from(b).ok()) else { return };
    let setup = Setup::parse(bytes);
    let length = usize::from(setup.length);
    let sent = message.payload[16..].get(..length).unwrap_or(&message.payload[16..]).to_vec();
    let (client, size) = (client.clone(), sent.len());
    let reply = Box::new(move |result: Result<Vec<u8>, Fault>| {
        let (status, mut data) = result.map_or_else(|fault| (fault.errno(), Vec::new()), |data| (0, data));
        let actual = match setup.is_in() {
            true => data.len(),
            false if status == 0 => size,
            false => 0,
        };
        data.resize(if setup.is_in() { length } else { 0 }, 0);
        let head = [&bytes[..], &status.to_le_bytes(), &(actual as u32).to_le_bytes()].concat();
        client.send(message.reply(kind::CONTROL_DONE, [head, data].concat()));
    });
    port.control(0, setup, sent, reply);
}

fn transfer(client: &Arc<Client>, port: &Arc<Port>, mut message: Message) {
    let (Some(endpoint), Some(length)) = (message.u32(0), message.u32(9)) else { return };
    let (endpoint, length) = (endpoint as u8, length as usize);
    if endpoint & 0x80 == 0 {
        let mut data = message.payload.split_off(13);
        data.truncate(length);
        let (client, size) = (client.clone(), data.len());
        let reply = Box::new(move |result: Result<Vec<u8>, Fault>| {
            let status = result.map_or_else(Fault::errno, |_| size as i32);
            client.send(message.reply(kind::TRANSFER_DONE, status.to_le_bytes().to_vec()));
        });
        return port.write(0, endpoint, data, reply);
    }
    if length > MAX_TRANSFER {
        return client.send_all(refusal(&message, Fault::Invalid.errno()));
    }
    let client = client.clone();
    // as long as the read, padded with zeros
    let reply = Box::new(move |result: Result<Vec<u8>, Fault>| {
        let (status, data) = result.map_or_else(|fault| (fault.errno(), Vec::new()), |data| (data.len() as i32, data));
        let payload = Fields::new(4 + length).put(0, &status.to_le_bytes()).put(4, &data).done();
        client.send(message.reply(kind::TRANSFER_DONE, payload));
    });
    port.read(0, endpoint, length, reply);
}

fn isochronous(client: &Arc<Client>, port: &Arc<Port>, mut message: Message) {
    let (Some(endpoint), Some(size), Some(count)) = (message.u32(0), message.u32(5), message.u32(13)) else { return };
    let (endpoint, size, count) = (endpoint as u8, size as usize, count as usize);
    let table = 17 + 12 * count.min(MAX_PACKETS);
    if count > MAX_PACKETS || message.payload.len() < table || size > MAX_TRANSFER {
        return client.send_all(refusal(&message, Fault::Invalid.errno()));
    }
    let data = message.payload.split_off(table);
    let sizes: Vec<usize> = (0..count).filter_map(|i| message.u32(17 + 12 * i)).map(|size| size as usize).collect();
    let is_in = endpoint & 0x80 != 0;
    // one after the other, without gaps
    let total = sizes.iter().try_fold(0usize, |sum, size| sum.checked_add(*size));
    if total.is_none_or(|total| total > if is_in { size } else { data.len() }) {
        return client.send_all(refusal(&message, Fault::Invalid.errno()));
    }
    let packets = if is_in {
        Packets::In(sizes.clone())
    } else {
        let mut rest = &data[..];
        Packets::Out(sizes.iter().filter_map(|size| rest.split_off(..*size)).map(<[u8]>::to_vec).collect())
    };
    let client = client.clone();
    let reply = Box::new(move |result: Result<Stream, Fault>| {
        let number = |n: usize| (n as u32).to_le_bytes();
        let packed = is_in && result.is_ok() && message.kind == kind::ISOCHRONOUS;
        let mut out = Vec::new();
        match &result {
            Ok(stream) => {
                out.extend(number(stream.packets.iter().map(|p| p.actual).sum()));
                out.extend(stream.frame.to_le_bytes());
                out.extend(number(stream.packets.iter().filter(|p| p.overflow).count()));
                for (size, packet) in sizes.iter().zip(&stream.packets) {
                    let status = if packet.overflow { EOVERFLOW } else { 0 };
                    out.extend([number(*size), number(packet.actual), status.to_le_bytes()].concat());
                }
            }
            Err(fault) => {
                out.extend([fault.errno().to_le_bytes(), [0; 4], [0; 4]].concat());
                sizes.iter().for_each(|size| out.extend([number(*size), [0; 4], EXDEV.to_le_bytes()].concat()));
            }
        }
        let start = out.len();
        if let Ok(stream) = result {
            for (size, packet) in sizes.iter().zip(stream.packets).filter(|_| is_in) {
                let end = out.len() + if packed { packet.actual } else { *size };
                out.extend(packet.data);
                out.resize(end, 0);
            }
        }
        if is_in && !packed {
            out.resize(start + size, 0);
        }
        client.send(message.reply(if packed { kind::ISOCHRONOUS_PACKED } else { kind::ISOCHRONOUS_DONE }, out));
    });
    port.stream(0, endpoint, packets, reply);
}

/// Answers a request that only reports success or an error.
fn status(message: &Message, status: i32) -> Option<Message> {
    let kind = match message.kind {
        kind::RESET | kind::RESET_AND_CONFIGURE => kind::RESET_DONE,
        kind::CLEAR_HALT => kind::CLEAR_HALT_DONE,
        kind::RESET_ENDPOINT => kind::RESET_ENDPOINT_DONE,
        kind::ABORT => kind::ABORT_DONE,
        kind::ABORT_AND_RESET => kind::ABORT_AND_RESET_DONE,
        _ => return None,
    };
    Some(message.reply(kind, status.to_le_bytes().to_vec()))
}

fn refusal(message: &Message, error: i32) -> Option<Message> {
    match message.kind {
        kind::CONTROL => {
            let setup = message.payload.get(8..16)?;
            Some(message.reply(kind::CONTROL_DONE, [setup, &error.to_le_bytes(), &[0; 4]].concat()))
        }
        kind::TRANSFER | kind::STREAM_TRANSFER => Some(message.reply(kind::TRANSFER_DONE, error.to_le_bytes().to_vec())),
        kind::ISOCHRONOUS | kind::OLD_ISOCHRONOUS => {
            Some(message.reply(kind::ISOCHRONOUS_DONE, [&error.to_le_bytes()[..], &[0; 8]].concat()))
        }
        kind::PORT_STATUS => Some(message.reply(kind::PORT_STATUS_DONE, [&error.to_le_bytes()[..], &[0; 2]].concat())),
        _ => status(message, error),
    }
}

/// A hub's view of the port: connected, enabled, powered, and the speed.
fn port_status(port: &Port) -> Vec<u8> {
    let speed: u16 = [0x200, 0, 0x400][port.descriptors.speed as usize];
    [&0i32.to_le_bytes()[..], &(0x103 | speed).to_le_bytes()].concat()
}

fn bind_result(port: &Port, result: i32) -> Message {
    let d = &port.descriptors;
    let payload = Fields::new(0x10156)
        .put(0, &result.to_le_bytes())
        .put(4, &[d.speed as u8])
        .put(5, &[&d.device[..], &d.configuration].concat())
        .text(0x10016, 122, d.product())
        .text(0x10096, 128, d.serial())
        .done();
    Message::new(kind::BOUND, port.address, payload)
}

struct Client {
    id: u64,
    /// Name and computer, as the client gave them.
    user: Mutex<[String; 2]>,
    outbox: Outbox,
}

impl Client {
    fn send(&self, message: Message) {
        self.outbox.send(message.bytes());
    }

    fn send_all(&self, messages: impl IntoIterator<Item = Message>) {
        messages.into_iter().for_each(|message| self.send(message));
    }
}
