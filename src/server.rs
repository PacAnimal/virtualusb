use std::collections::{HashMap, VecDeque};
use std::io::{self, BufReader};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::Duration;

use crate::device::{Descriptors, Device, Host, Setup, Stall};
use crate::protocol::{Fields, Message, kind, text};

/// The number of devices the server is licensed for. One means no licence, which the client accepts on port 7575 only.
/// Anything higher would claim a licence this server does not have.
const UNLICENSED: [u8; 2] = [1, 0];
const FIRST_ADDRESS: u32 = 11;
const KEEPALIVE_EVERY: Duration = Duration::from_secs(4);
/// The client pings every 3 s, so a silent one is gone.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(20);

/// Keeps a client from making the server allocate without bound.
const MAX_TRANSFER: u32 = 16 << 20;

// linux errno values, which is what the client expects
const ENOENT: i32 = -2;
const ENODEV: i32 = -19;
const EINVAL: i32 = -22;
const EPIPE: i32 = -32;
const ESHUTDOWN: i32 = -108;

const BIND_OK: i32 = 1;
const BIND_ERROR: i32 = -1;

const IDLE: u8 = 1;
const IN_USE: u8 = 3;

/// Offers devices to VirtualHere clients. Whoever can connect can use the devices, so listen on localhost
/// unless that is what you want.
pub struct Server {
    name: String,
    ports: Vec<Arc<Port>>,
    listener: TcpListener,
}

impl Server {
    /// `name` is how the client lists the server. The client only uses devices from port 7575.
    pub fn bind(name: &str, at: impl ToSocketAddrs) -> io::Result<Self> {
        Ok(Self { name: name.into(), ports: Vec::new(), listener: TcpListener::bind(at)? })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn plug(mut self, device: impl Device + 'static) -> Self {
        let address = FIRST_ADDRESS + self.ports.len() as u32;
        let descriptors = device.descriptors().clone();
        self.ports.push(Arc::new(Port { address, descriptors, device: Mutex::new(Box::new(device)), pipes: Mutex::default() }));
        self
    }

    /// Serves clients until the listener fails.
    pub fn run(self) -> io::Result<()> {
        let hub = Arc::new(Hub { name: self.name, ports: self.ports, clients: Mutex::default(), next_client: AtomicU64::new(1) });
        for stream in self.listener.incoming() {
            let (hub, stream) = (hub.clone(), stream?);
            thread::spawn(move || hub.serve(stream));
        }
        Ok(())
    }
}

struct Hub {
    name: String,
    ports: Vec<Arc<Port>>,
    clients: Mutex<Vec<Arc<Client>>>,
    next_client: AtomicU64,
}

impl Hub {
    fn serve(&self, stream: TcpStream) {
        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
        let Ok((client, outbox)) = Client::new(id, &stream) else { return };
        let client = Arc::new(client);
        lock(&self.clients).push(client.clone());
        thread::scope(|scope| {
            let to = &stream;
            scope.spawn(move || write_all(to, &outbox));
            let mut from = BufReader::new(&stream);
            while let Ok(message) = Message::read(&mut from) {
                self.handle(&client, &message);
            }
            lock(&self.clients).retain(|c| c.id != client.id);
            for port in &self.ports {
                if port.detach(&client) {
                    self.announce(port);
                }
            }
            client.close();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        });
    }

    fn handle(&self, client: &Arc<Client>, message: &Message) {
        match message.kind {
            kind::HELLO => {
                *lock(&client.user) = [text(&message.payload, 0, 64), text(&message.payload, 64, 64)];
                client.send(Message::new(kind::SERVER_INFO, 0, self.info(client)));
            }
            kind::LIST => self.ports.iter().for_each(|port| client.send(port.listing())),
            kind::PING => client.send(Message::new(kind::PONG, 0, Vec::new())),
            kind::KEEPALIVE_ECHO => {}
            _ => match self.ports.iter().find(|port| port.address == message.address) {
                Some(port) => self.handle_device(client, port, message),
                None => client.send_all(refusal(message, ENODEV)),
            },
        }
    }

    fn handle_device(&self, client: &Arc<Client>, port: &Arc<Port>, message: &Message) {
        match message.kind {
            kind::BIND => {
                let bound = port.attach(client);
                client.send(port.bind_result(if bound { BIND_OK } else { BIND_ERROR }));
                if bound {
                    self.announce(port);
                }
            }
            kind::UNBIND => {
                if port.detach(client) {
                    client.send(Message::new(kind::UNBOUND, port.address, 1u32.to_le_bytes().to_vec()));
                    self.announce(port);
                }
            }
            _ if !port.is_bound_to(client) => client.send_all(refusal(message, ENODEV)),
            kind::CONTROL => client.send_all(port.control(message)),
            kind::TRANSFER | kind::STREAM_TRANSFER => port.transfer(message),
            kind::RESET | kind::RESET_AND_CONFIGURE => {
                port.reset();
                client.send_all(status(message, 0));
            }
            kind::ABORT | kind::ABORT_AND_RESET => {
                port.abort(message.u32(0).unwrap_or(0) as u8);
                client.send_all(status(message, 0));
            }
            _ => client.send_all(match message.kind {
                kind::PORT_STATUS => Some(message.reply(kind::PORT_STATUS_DONE, port.status())),
                _ => status(message, 0),
            }),
        }
    }

    fn announce(&self, port: &Port) {
        let listing = port.listing();
        lock(&self.clients).iter().for_each(|client| client.send(listing.clone()));
    }

    fn info(&self, client: &Client) -> Vec<u8> {
        Fields::new(0x2d4)
            .put(0, &[8])
            .text(1, 128, &self.name)
            .text(129, 37, &self.name)
            .put(166, &UNLICENSED)
            .put(168, &client.token())
            // the server version whose protocol this speaks
            .put(184, &[4, 8, 9])
            .text(188, 256, &self.name)
            .text(444, 256, "lo")
            .done()
    }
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
        kind::PORT_STATUS => Some(message.reply(kind::PORT_STATUS_DONE, [&error.to_le_bytes()[..], &[0; 2]].concat())),
        _ => status(message, error),
    }
}

struct Client {
    id: u64,
    /// Name and computer, as the client gave them.
    user: Mutex<[String; 2]>,
    outbox: mpsc::Sender<Message>,
    open: AtomicBool,
}

impl Client {
    fn new(id: u64, stream: &TcpStream) -> io::Result<(Self, mpsc::Receiver<Message>)> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
        stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
        let (outbox, receiver) = mpsc::channel();
        Ok((Self { id, user: Mutex::default(), outbox, open: AtomicBool::new(true) }, receiver))
    }

    /// Identifies the connection, so the client can tell its own devices from those others are using.
    fn token(&self) -> [u8; 16] {
        (u128::from(self.id) << 64 | 0x7669_7274_7561_6c75).to_le_bytes()
    }

    fn send(&self, message: Message) {
        if self.open.load(Ordering::Acquire) {
            let _ = self.outbox.send(message);
        }
    }

    fn send_all(&self, messages: impl IntoIterator<Item = Message>) {
        messages.into_iter().for_each(|message| self.send(message));
    }

    /// Wakes the writer, which stops at the first message it finds after this.
    fn close(&self) {
        self.open.store(false, Ordering::Release);
        let _ = self.outbox.send(Message::new(kind::KEEPALIVE, 0, Vec::new()));
    }
}

fn write_all(stream: &TcpStream, outbox: &mpsc::Receiver<Message>) {
    let mut to = stream;
    let mut count = 0u32;
    loop {
        let message = match outbox.recv_timeout(KEEPALIVE_EVERY) {
            // the empty keepalive from Client::close
            Ok(message) if message.kind == kind::KEEPALIVE => return,
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                count = count.wrapping_add(1);
                Message::new(kind::KEEPALIVE, 0, count.to_le_bytes().to_vec())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        if message.write(&mut to).is_err() {
            // unblocks the reader, which cleans up
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }
    }
}

/// One device and its connection to a computer.
///
/// `device` may be held while taking `pipes`, never the other way around: a device sends data from its own callbacks.
pub(crate) struct Port {
    address: u32,
    descriptors: Descriptors,
    device: Mutex<Box<dyn Device>>,
    pipes: Mutex<Pipes>,
}

#[derive(Default)]
struct Pipes {
    client: Option<Arc<Client>>,
    /// Goes up at every attach, detach and reset, which cuts off hosts handed out earlier.
    session: u64,
    configuration: u8,
    /// Reads the computer has posted, per endpoint.
    reads: HashMap<u8, VecDeque<Read>>,
    /// Transfers from the device that nobody has read yet, per endpoint.
    ready: HashMap<u8, VecDeque<Result<Transfer, Stall>>>,
}

struct Transfer {
    data: Vec<u8>,
    /// How much of it has been read.
    done: usize,
}

struct Read {
    request: Message,
    length: usize,
}

impl Read {
    /// Replies are always as long as the read, padded with zeros.
    fn finish(self, client: &Client, result: Result<&[u8], i32>) {
        let status = result.map_or_else(|error| error, |data| data.len() as i32);
        let reply = Fields::new(4 + self.length).put(0, &status.to_le_bytes()).put(4, result.unwrap_or_default()).done();
        client.send(self.request.reply(kind::TRANSFER_DONE, reply));
    }
}

impl Pipes {
    /// Matches waiting data with waiting reads. A read ends when it is full or the transfer is over.
    fn pump(&mut self, endpoint: u8) {
        let (Some(client), Some(reads), Some(ready)) = (&self.client, self.reads.get_mut(&endpoint), self.ready.get_mut(&endpoint)) else {
            return;
        };
        while !reads.is_empty() && !ready.is_empty() {
            let read = reads.pop_front().unwrap();
            let Ok(transfer) = &mut ready[0] else {
                ready.pop_front();
                read.finish(client, Err(EPIPE));
                continue;
            };
            let start = transfer.done;
            transfer.done = transfer.data.len().min(start + read.length);
            read.finish(client, Ok(&transfer.data[start..transfer.done]));
            if transfer.done == transfer.data.len() {
                ready.pop_front();
            }
        }
    }

    fn fail_reads(&mut self, endpoint: Option<u8>, error: i32) {
        let Some(client) = &self.client else { return };
        for (_, reads) in self.reads.iter_mut().filter(|(at, _)| endpoint.is_none_or(|e| e == **at)) {
            reads.drain(..).for_each(|read| read.finish(client, Err(error)));
        }
    }

    fn restart(&mut self) -> u64 {
        self.session += 1;
        self.configuration = 0;
        self.ready.clear();
        self.session
    }
}

impl Port {
    pub(crate) fn queue(&self, session: u64, endpoint: u8, data: Result<Vec<u8>, Stall>) -> bool {
        let mut pipes = lock(&self.pipes);
        if pipes.session != session || pipes.client.is_none() {
            return false;
        }
        pipes.ready.entry(endpoint).or_default().push_back(data.map(|data| Transfer { data, done: 0 }));
        pipes.pump(endpoint);
        true
    }

    pub(crate) fn queued(&self, session: u64, endpoint: u8) -> usize {
        let pipes = lock(&self.pipes);
        if pipes.session == session { pipes.ready.get(&endpoint).map_or(0, VecDeque::len) } else { 0 }
    }

    pub(crate) fn clear(&self, session: u64, endpoint: u8) {
        let mut pipes = lock(&self.pipes);
        if pipes.session == session {
            pipes.ready.remove(&endpoint);
        }
    }

    fn is_bound_to(&self, client: &Client) -> bool {
        lock(&self.pipes).client.as_ref().is_some_and(|c| c.id == client.id)
    }

    fn attach(self: &Arc<Self>, client: &Arc<Client>) -> bool {
        let mut device = lock(&self.device);
        let session = {
            let mut pipes = lock(&self.pipes);
            if pipes.client.is_some() {
                return false;
            }
            pipes.client = Some(client.clone());
            pipes.restart()
        };
        device.attached(Host { port: self.clone(), session });
        true
    }

    fn detach(&self, client: &Client) -> bool {
        let mut device = lock(&self.device);
        {
            let mut pipes = lock(&self.pipes);
            if pipes.client.as_ref().is_none_or(|c| c.id != client.id) {
                return false;
            }
            pipes.fail_reads(None, ESHUTDOWN);
            pipes.client = None;
            pipes.restart();
        }
        device.detached();
        true
    }

    fn reset(self: &Arc<Self>) {
        let mut device = lock(&self.device);
        let session = {
            let mut pipes = lock(&self.pipes);
            pipes.fail_reads(None, ESHUTDOWN);
            pipes.restart()
        };
        device.attached(Host { port: self.clone(), session });
    }

    fn abort(&self, endpoint: u8) {
        lock(&self.pipes).fail_reads(Some(endpoint), ENOENT);
    }

    fn control(&self, message: &Message) -> Option<Message> {
        let bytes: &[u8; 8] = message.payload.get(8..16)?.try_into().ok()?;
        let setup = Setup::parse(bytes);
        let length = setup.length as usize;
        let sent = message.payload[16..].get(..length).unwrap_or(&message.payload[16..]);
        let result = self.standard(setup).unwrap_or_else(|| lock(&self.device).control(setup, sent));
        let (status, mut data) = result.map_or((EPIPE, Vec::new()), |data| (0, data));
        data.truncate(length);
        let actual = match setup.is_in() {
            true => data.len(),
            false if status == 0 => sent.len(),
            false => 0,
        };
        data.resize(if setup.is_in() { length } else { 0 }, 0);
        let head = [&bytes[..], &status.to_le_bytes(), &(actual as u32).to_le_bytes()].concat();
        Some(message.reply(kind::CONTROL_DONE, [head, data].concat()))
    }

    /// The requests every device must answer. None leaves it to the device.
    fn standard(&self, setup: Setup) -> Option<Result<Vec<u8>, Stall>> {
        const OK: Option<Result<Vec<u8>, Stall>> = Some(Ok(Vec::new()));
        match (setup.request_type, setup.request) {
            (0x80 | 0x81, 6) => Some(self.descriptors.find(setup.value, setup.index).ok_or(Stall)),
            (0x80..=0x82, 0) => Some(Ok(vec![0; 2])),
            (0x80, 8) => Some(Ok(vec![lock(&self.pipes).configuration])),
            (0x00, 9) => {
                lock(&self.pipes).configuration = setup.value as u8;
                OK
            }
            (0x81, 10) => Some(Ok(vec![0])),
            // clear feature, set feature
            (0x00..=0x02, 1 | 3) => OK,
            (0x01, 11) if setup.value == 0 => OK,
            _ => None,
        }
    }

    fn transfer(&self, message: &Message) {
        let (Some(endpoint), Some(length)) = (message.u32(0), message.u32(9)) else { return };
        let endpoint = endpoint as u8;
        if endpoint & 0x80 != 0 && length > MAX_TRANSFER {
            if let Some(client) = &lock(&self.pipes).client {
                client.send_all(refusal(message, EINVAL));
            }
            return;
        }
        if endpoint & 0x80 != 0 {
            let mut pipes = lock(&self.pipes);
            let read = Read { request: message.reply(message.kind, Vec::new()), length: length as usize };
            pipes.reads.entry(endpoint).or_default().push_back(read);
            pipes.pump(endpoint);
            return;
        }
        let data = &message.payload[13..];
        let data = data.get(..length as usize).unwrap_or(data);
        lock(&self.device).received(endpoint, data);
        if let Some(client) = &lock(&self.pipes).client {
            client.send(message.reply(kind::TRANSFER_DONE, (data.len() as u32).to_le_bytes().to_vec()));
        }
    }

    /// A hub's view of the port: connected, enabled, powered, and the speed.
    fn status(&self) -> Vec<u8> {
        let speed: u16 = [0x200, 0, 0x400][self.descriptors.speed as usize];
        [&0i32.to_le_bytes()[..], &(0x103 | speed).to_le_bytes()].concat()
    }

    fn bind_result(&self, result: i32) -> Message {
        let d = &self.descriptors;
        let payload = Fields::new(0x10156)
            .put(0, &result.to_le_bytes())
            .put(4, &[d.speed as u8])
            .put(5, &[&d.device[..], &d.configuration].concat())
            .text(0x10016, 122, d.string(2))
            .text(0x10096, 128, d.string(3))
            .done();
        Message::new(kind::BOUND, self.address, payload)
    }

    /// The device as the client lists it.
    fn listing(&self) -> Message {
        let d = &self.descriptors;
        let mut fields = Fields::new(0x23b)
            .put(0, &d.device[8..12])
            .text(4, 64, d.string(1))
            .text(68, 64, d.string(2))
            .put(132, &self.address.to_le_bytes())
            .put(136, &[IDLE])
            .put(221, &[d.device[17], d.configuration[4]])
            .put(223, &d.interface_class())
            .text(306, 128, d.string(3))
            .put(499, &[1, 1]);
        if let Some(client) = &lock(&self.pipes).client {
            let [user, computer] = lock(&client.user).clone();
            fields = fields.put(136, &[IN_USE]).put(137, &client.token()).text(226, 64, &user).text(434, 64, &computer);
        }
        Message::new(kind::DEVICE, 0, fields.done())
    }
}

/// A device that panicked must not take the other devices and clients with it.
fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
