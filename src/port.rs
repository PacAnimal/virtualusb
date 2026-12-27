//! One device and its connection to a computer, whatever the protocol in between.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::descriptors::{Descriptors, Endpoint, Slot, Transfer};
use crate::function::{Control, Host, Received, Setup, Token};

/// Things that may wait for a slow function to hear of them. More are refused, which takes a computer that means harm.
const MAX_BACKLOG: usize = 4096;
/// Isochronous packets that may wait besides, a second of sound. More are lost, as on a real bus. There is room for the
/// longest transfer, whose packets come all at once.
const MAX_LATE_PACKETS: usize = 1024;
/// Transfers that a computer may have waiting, and the bytes in them.
const MAX_WAITING: usize = 1024;
const MAX_WAITING_BYTES: usize = 128 << 20;

/// Why a transfer failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The device refused.
    Stall,
    /// The computer changed its mind.
    Aborted,
    /// The device is gone, or was reset.
    Gone,
    /// No sense in it.
    Invalid,
    /// More than fits.
    TooMuch,
}

impl Fault {
    /// As a negative Linux errno value, which is what both protocols use.
    pub fn errno(self) -> i32 {
        match self {
            Self::Stall => -32,
            Self::Aborted => -2,
            Self::Gone => -108,
            Self::Invalid => -22,
            Self::TooMuch => -12,
        }
    }
}

/// Called once, with the data for the computer. Runs with the port locked, so it may only pass the answer on.
pub(crate) type Reply = Box<dyn FnOnce(Result<Vec<u8>, Fault>) + Send>;
pub(crate) type StreamReply = Box<dyn FnOnce(Result<Stream, Fault>) + Send>;

/// A finished isochronous transfer.
pub(crate) struct Stream {
    pub frame: u32,
    pub packets: Vec<Packet>,
}

pub(crate) struct Packet {
    /// Empty for packets from the computer.
    pub data: Vec<u8>,
    pub actual: usize,
    /// The device had more to say than there was room for.
    pub overflow: bool,
}

pub(crate) enum Packets {
    /// The room in each.
    In(Vec<usize>),
    Out(Vec<Vec<u8>>),
}

impl Packets {
    fn len(&self) -> usize {
        match self {
            Self::In(sizes) => sizes.len(),
            Self::Out(data) => data.len(),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::In(sizes) => sizes.iter().sum(),
            Self::Out(data) => data.iter().map(Vec::len).sum(),
        }
    }
}

pub(crate) struct Port {
    pub address: u32,
    pub descriptors: Descriptors,
    /// To the device's own thread.
    events: mpsc::Sender<Event>,
    pipes: Mutex<Pipes>,
    /// Wakes the thread that keeps time.
    tick: Condvar,
    /// How many events the device's thread has yet to get to, without packets.
    backlog: AtomicUsize,
    late_packets: AtomicUsize,
    born: Instant,
    /// Takes the device out of the server.
    broken: Box<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct Pipes {
    /// The connection that uses the device.
    owner: Option<u64>,
    /// Goes up at every attach, detach and reset, which cuts off hosts handed out earlier.
    session: u64,
    unplugged: bool,
    configuration: u8,
    /// Settings other than 0, per interface.
    alternates: HashMap<u8, u8>,
    /// Reads the computer has posted, per endpoint.
    reads: HashMap<u8, VecDeque<Read>>,
    /// Transfers from the device that nobody has read yet, per endpoint. None is a stall.
    ready: HashMap<u8, VecDeque<Option<Unread>>>,
    /// Requests and data the device has yet to answer.
    pending: BTreeMap<u64, Pending>,
    last_pending: u64,
    streams: HashMap<u8, Schedule>,
}

struct Unread {
    data: Vec<u8>,
    /// How much of it has been read.
    done: usize,
}

struct Read {
    key: u32,
    length: usize,
    reply: Reply,
}

struct Pending {
    key: u32,
    endpoint: u8,
    /// None for data.
    setup: Option<Setup>,
    /// Until the device gets it.
    data: Vec<u8>,
    size: usize,
    /// Whether the device has been told. One transfer of an endpoint waits for the other.
    told: bool,
    reply: Reply,
}

/// The transfers of an isochronous endpoint, which finish by the clock and not when there is data.
struct Schedule {
    /// When the last one is over.
    end: Instant,
    waiting: VecDeque<Timed>,
}

struct Timed {
    key: u32,
    due: Instant,
    frame: u32,
    packets: Packets,
    reply: StreamReply,
}

enum Event {
    Attached(u64),
    Detached,
    Configured(bool),
    Alternate(u8, u8),
    Cleared(u8),
    /// Something pending.
    Pending(u64),
    /// From an isochronous endpoint, in this session.
    Packet(u64, Received),
    Unplugged,
}

impl Port {
    /// Starts the device. `broken` is called when it fails. The threads end when it is unplugged.
    pub fn start(
        address: u32,
        descriptors: Descriptors,
        slots: Vec<Slot>,
        broken: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<(Arc<Self>, Vec<JoinHandle<()>>)> {
        let (events, received) = mpsc::channel();
        let port = Arc::new(Self {
            address,
            descriptors,
            events,
            pipes: Mutex::default(),
            tick: Condvar::new(),
            backlog: AtomicUsize::new(0),
            late_packets: AtomicUsize::new(0),
            born: Instant::now(),
            broken: Box::new(broken),
        });
        let mut threads = Vec::new();
        let device = port.clone();
        threads.push(thread::Builder::new().spawn(move || device.work(slots, &received))?);
        if port.descriptors.has_isochronous() {
            let clock = port.clone();
            let started = thread::Builder::new().spawn(move || clock.keep_time());
            threads.push(started.inspect_err(|_| _ = port.unplug())?);
        }
        Ok((port, threads))
    }

    fn work(self: &Arc<Self>, mut slots: Vec<Slot>, events: &mpsc::Receiver<Event>) {
        let calls = AssertUnwindSafe(|| {
            while let Ok(event) = events.recv() {
                if matches!(event, Event::Unplugged) {
                    break;
                }
                let waiting = if matches!(event, Event::Packet(..)) { &self.late_packets } else { &self.backlog };
                waiting.fetch_sub(1, Ordering::Relaxed);
                self.deliver(&mut slots, event);
            }
        });
        if catch_unwind(calls).is_err() {
            self.fail();
        }
        // a second panic, while it is taken apart, has nobody left to bother
        let _ = catch_unwind(AssertUnwindSafe(move || drop(slots)));
    }

    /// Unplugs a device that cannot go on.
    pub fn fail(&self) {
        (self.broken)();
    }

    fn deliver(self: &Arc<Self>, slots: &mut [Slot], event: Event) {
        match event {
            Event::Attached(session) => {
                slots.iter_mut().for_each(|slot| slot.function.attached(Host { port: self.clone(), session }));
            }
            Event::Detached => slots.iter_mut().for_each(|slot| slot.function.detached()),
            Event::Configured(active) => slots.iter_mut().for_each(|slot| slot.function.configured(active)),
            Event::Alternate(interface, setting) => {
                if let Some(slot) = with_interface(slots, interface) {
                    slot.function.alternate(interface, setting);
                }
            }
            Event::Cleared(endpoint) => {
                if let Some(slot) = with_endpoint(slots, endpoint) {
                    slot.function.halt_cleared(endpoint);
                }
            }
            Event::Pending(id) => {
                let taken = self.lock().pending.get_mut(&id).map(|p| (p.endpoint, p.setup, std::mem::take(&mut p.data)));
                // it may have been cancelled
                let Some((endpoint, setup, data)) = taken else { return };
                let token = Token::new(self.clone(), id);
                match setup {
                    Some(setup) => {
                        let request = Control { token, setup, data };
                        if let Some(slot) = for_request(slots, &setup) {
                            slot.function.control(request);
                        }
                    }
                    None => receive(slots, Received { token, endpoint, data }),
                }
            }
            Event::Packet(session, packet) => {
                if self.is_current(session) {
                    receive(slots, packet);
                }
            }
            Event::Unplugged => {}
        }
    }

    /// Tells the device's thread. Done with the port locked, so that everybody's news arrives in order.
    fn tell(&self, event: Event) {
        self.backlog.fetch_add(1, Ordering::Relaxed);
        let _ = self.events.send(event);
    }

    fn is_swamped(&self) -> bool {
        self.backlog.load(Ordering::Relaxed) >= MAX_BACKLOG
    }

    pub fn owner(&self) -> Option<u64> {
        self.lock().owner
    }

    pub fn is_unplugged(&self) -> bool {
        self.lock().unplugged
    }

    pub fn attach(&self, owner: u64) -> bool {
        let mut pipes = self.lock();
        if pipes.owner.is_some() || pipes.unplugged || self.is_swamped() {
            return false;
        }
        pipes.owner = Some(owner);
        let session = pipes.restart();
        self.tell(Event::Attached(session));
        true
    }

    pub fn detach(&self, owner: u64) -> bool {
        let mut pipes = self.lock();
        let is_owner = pipes.owner == Some(owner);
        if is_owner {
            self.release(&mut pipes);
        }
        is_owner
    }

    fn release(&self, pipes: &mut Pipes) {
        pipes.restart();
        pipes.owner = None;
        self.tell(Event::Detached);
    }

    /// Starts over. With `restore`, the configuration and settings are chosen again.
    pub fn reset(&self, restore: bool) -> Result<(), Fault> {
        let mut pipes = self.lock();
        if pipes.owner.is_none() {
            return Err(Fault::Gone);
        }
        if self.is_swamped() {
            return Err(Fault::TooMuch);
        }
        let (configuration, alternates) = (pipes.configuration, pipes.alternates.clone());
        let session = pipes.restart();
        self.tell(Event::Attached(session));
        if restore && configuration != 0 {
            pipes.configuration = configuration;
            self.tell(Event::Configured(true));
            for (interface, setting) in alternates.into_iter().filter(|(_, setting)| *setting != 0) {
                pipes.alternates.insert(interface, setting);
                self.tell(Event::Alternate(interface, setting));
            }
        }
        Ok(())
    }

    /// Ends the device for good, and returns the connection that was using it.
    pub fn unplug(&self) -> Option<u64> {
        let mut pipes = self.lock();
        let owner = pipes.owner;
        if owner.is_some() {
            self.release(&mut pipes);
        }
        pipes.unplugged = true;
        let _ = self.events.send(Event::Unplugged);
        self.tick.notify_all();
        owner
    }

    /// `key` is what the connection calls the transfer, for when it wants to cancel it.
    pub fn control(&self, key: u32, setup: Setup, data: Vec<u8>, reply: Reply) {
        let reply: Reply = Box::new(move |result| {
            reply(result.map(|mut data| {
                data.truncate(if setup.is_in() { setup.length.into() } else { 0 });
                data
            }));
        });
        match self.standard(setup) {
            Some(result) => reply(result),
            None => self.pend(key, 0, Some(setup), data, reply),
        }
    }

    pub fn write(&self, key: u32, endpoint: u8, data: Vec<u8>, reply: Reply) {
        if !self.has(endpoint, false) {
            return reply(Err(Fault::Invalid));
        }
        self.pend(key, endpoint, None, data, reply);
    }

    pub fn read(&self, key: u32, endpoint: u8, length: usize, reply: Reply) {
        if !self.has(endpoint, false) {
            return reply(Err(Fault::Invalid));
        }
        let mut pipes = self.lock();
        if let Err(fault) = pipes.admit(length) {
            return reply(Err(fault));
        }
        pipes.reads.entry(endpoint).or_default().push_back(Read { key, length, reply });
        pipes.pump(endpoint);
    }

    /// Isochronous, either way.
    pub fn stream(&self, key: u32, endpoint: u8, packets: Packets, reply: StreamReply) {
        let found = self.endpoint(endpoint).filter(|e| e.transfer == Transfer::Isochronous && packets.len() > 0);
        let Some(Endpoint { interval, .. }) = found else { return reply(Err(Fault::Invalid)) };
        let mut pipes = self.lock();
        if let Err(fault) = pipes.admit(packets.bytes()) {
            return reply(Err(fault));
        }
        let now = Instant::now();
        let schedule = pipes.streams.entry(endpoint).or_insert_with(|| Schedule { end: now, waiting: VecDeque::new() });
        let start = schedule.end.max(now);
        schedule.end = start + interval * packets.len() as u32;
        let frame = start.duration_since(self.born).as_millis() as u32 & 0x7ff;
        schedule.waiting.push_back(Timed { key, due: schedule.end, frame, packets, reply });
        self.tick.notify_all();
    }

    /// Finishes isochronous transfers when their time has come, until the device is unplugged.
    fn keep_time(&self) {
        let mut pipes = self.lock();
        while !pipes.unplugged {
            let next = pipes.streams.iter().filter_map(|(endpoint, s)| Some((s.waiting.front()?.due, *endpoint))).min();
            let left = next.map(|(due, _)| due.saturating_duration_since(Instant::now()));
            pipes = match (next, left) {
                (Some((_, endpoint)), Some(Duration::ZERO)) => {
                    self.complete(&mut pipes, endpoint);
                    pipes
                }
                (_, Some(left)) => self.tick.wait_timeout(pipes, left).map_or_else(|e| e.into_inner().0, |(pipes, _)| pipes),
                _ => self.tick.wait(pipes).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    fn complete(&self, pipes: &mut Pipes, endpoint: u8) {
        let Some(timed) = pipes.streams.get_mut(&endpoint).and_then(|s| s.waiting.pop_front()) else { return };
        let packets = match timed.packets {
            Packets::In(sizes) => {
                let mut ready = pipes.ready.get_mut(&endpoint);
                let mut next = |room: usize| {
                    let mut data = ready.as_mut().and_then(|r| r.pop_front()).flatten().map_or(Vec::new(), |unread| unread.data);
                    let overflow = data.len() > room;
                    data.truncate(room);
                    Packet { actual: data.len(), data, overflow }
                };
                sizes.into_iter().map(&mut next).collect()
            }
            Packets::Out(all) => all
                .into_iter()
                .map(|data| {
                    let actual = data.len();
                    self.pass_on(pipes.session, endpoint, data);
                    Packet { data: Vec::new(), actual, overflow: false }
                })
                .collect(),
        };
        (timed.reply)(Ok(Stream { frame: timed.frame, packets }));
    }

    fn pass_on(&self, session: u64, endpoint: u8, data: Vec<u8>) {
        // only the clock adds any
        if self.late_packets.load(Ordering::Relaxed) < MAX_LATE_PACKETS {
            self.late_packets.fetch_add(1, Ordering::Relaxed);
            let _ = self.events.send(Event::Packet(session, Received { token: Token::none(), endpoint, data }));
        }
    }

    /// Cancels all transfers of an endpoint.
    pub fn abort(&self, endpoint: u8) {
        self.lock().fail(Fault::Aborted, |at, _| at == endpoint);
    }

    /// Cancels one transfer. False when it had finished already.
    pub fn cancel(&self, key: u32) -> bool {
        let mut pipes = self.lock();
        let found = pipes.fail(Fault::Aborted, |_, k| k == key) > 0;
        self.advance(&mut pipes);
        found
    }

    /// The endpoint, as it is in the setting the computer chose.
    pub fn endpoint(&self, address: u8) -> Option<Endpoint> {
        let pipes = self.lock();
        self.descriptors.endpoint(address, |interface| pipes.alternates.get(&interface).copied().unwrap_or(0))
    }

    fn has(&self, endpoint: u8, isochronous: bool) -> bool {
        self.endpoint(endpoint).is_some_and(|e| (e.transfer == Transfer::Isochronous) == isochronous)
    }

    fn pend(&self, key: u32, endpoint: u8, setup: Option<Setup>, data: Vec<u8>, reply: Reply) {
        let mut pipes = self.lock();
        let admitted = if self.is_swamped() { Err(Fault::TooMuch) } else { pipes.admit(data.len()) };
        if let Err(fault) = admitted {
            return reply(Err(fault));
        }
        pipes.last_pending += 1;
        let (id, size) = (pipes.last_pending, data.len());
        pipes.pending.insert(id, Pending { key, endpoint, setup, data, size, told: false, reply });
        self.advance(&mut pipes);
    }

    /// Tells the device of the first pending transfer of each endpoint, once.
    fn advance(&self, pipes: &mut Pipes) {
        let mut seen = 0u32;
        for (id, pending) in &mut pipes.pending {
            let bit = 1 << (pending.endpoint & 15);
            if seen & bit == 0 && !pending.told {
                pending.told = true;
                self.tell(Event::Pending(*id));
            }
            seen |= bit;
        }
    }

    pub fn finish(&self, id: u64, result: Result<Vec<u8>, Fault>) {
        let mut pipes = self.lock();
        if let Some(pending) = pipes.pending.remove(&id) {
            (pending.reply)(result);
            self.advance(&mut pipes);
        }
    }

    pub fn is_current(&self, session: u64) -> bool {
        let pipes = self.lock();
        pipes.session == session && pipes.owner.is_some()
    }

    pub fn queue(&self, session: u64, endpoint: u8, data: Option<Vec<u8>>) -> bool {
        if endpoint & 0x80 == 0 || !self.descriptors.has_endpoint(endpoint) {
            return false;
        }
        let mut pipes = self.lock();
        if pipes.session != session || pipes.owner.is_none() {
            return false;
        }
        pipes.ready.entry(endpoint).or_default().push_back(data.map(|data| Unread { data, done: 0 }));
        pipes.pump(endpoint);
        true
    }

    pub fn queued(&self, session: u64, endpoint: u8) -> usize {
        let pipes = self.lock();
        if pipes.session == session { pipes.ready.get(&endpoint).map_or(0, VecDeque::len) } else { 0 }
    }

    pub fn clear(&self, session: u64, endpoint: u8) {
        let mut pipes = self.lock();
        if pipes.session == session {
            pipes.ready.remove(&endpoint);
        }
    }

    /// The requests every device must answer. None leaves it to the device.
    fn standard(&self, setup: Setup) -> Option<Result<Vec<u8>, Fault>> {
        const OK: Option<Result<Vec<u8>, Fault>> = Some(Ok(Vec::new()));
        const NO: Option<Result<Vec<u8>, Fault>> = Some(Err(Fault::Stall));
        let [low, _] = setup.index.to_le_bytes();
        match (setup.request_type, setup.request) {
            // get descriptor. A function may have some that nobody foresaw
            (0x80 | 0x81, 6) => self.descriptors.find(setup.value, setup.index).map(Ok),
            // get status
            (0x80..=0x82, 0) => Some(Ok(vec![0; 2])),
            // get and set configuration
            (0x80, 8) => Some(Ok(vec![self.lock().configuration])),
            (0x00, 9) => {
                if self.is_swamped() {
                    return NO;
                }
                if setup.value != 0 && setup.value != self.descriptors.configuration[5].into() {
                    return NO;
                }
                let mut pipes = self.lock();
                pipes.configuration = setup.value as u8;
                let changed: Vec<u8> = pipes.alternates.drain().map(|(interface, _)| interface).collect();
                for interface in changed {
                    self.set_alternate(&mut pipes, interface, 0);
                }
                self.tell(Event::Configured(setup.value != 0));
                OK
            }
            // get and set interface
            (0x81, 10) if self.descriptors.has_setting(low, 0) => Some(Ok(vec![self.lock().alternates.get(&low).copied().unwrap_or(0)])),
            (0x01, 11) if self.is_swamped() => NO,
            (0x01, 11) => {
                let Some(setting) = u8::try_from(setup.value).ok().filter(|s| self.descriptors.has_setting(low, *s)) else {
                    return NO;
                };
                let mut pipes = self.lock();
                if pipes.alternates.insert(low, setting).unwrap_or(0) != setting {
                    self.set_alternate(&mut pipes, low, setting);
                }
                OK
            }
            // clear feature: endpoint halt
            (0x02, 1) if setup.value == 0 => Some(self.clear_halt(low).map(|()| Vec::new())),
            // clear feature, set feature
            (0x00..=0x02, 1 | 3) => OK,
            _ => None,
        }
    }

    pub fn clear_halt(&self, endpoint: u8) -> Result<(), Fault> {
        let pipes = self.lock();
        if pipes.owner.is_some() && self.descriptors.has_endpoint(endpoint) {
            if self.is_swamped() {
                return Err(Fault::TooMuch);
            }
            self.tell(Event::Cleared(endpoint));
        }
        Ok(())
    }

    /// What was queued for the old setting is of no use to the new one.
    fn set_alternate(&self, pipes: &mut Pipes, interface: u8, setting: u8) {
        for endpoint in self.descriptors.addresses(interface) {
            pipes.ready.remove(&endpoint);
        }
        self.tell(Event::Alternate(interface, setting));
    }

    /// Nothing that runs with the lock held is left half done by a panic.
    fn lock(&self) -> MutexGuard<'_, Pipes> {
        self.pipes.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Pipes {
    /// Whether there is a computer, and room for one more transfer.
    fn admit(&self, bytes: usize) -> Result<(), Fault> {
        if self.owner.is_none() {
            return Err(Fault::Gone);
        }
        let reads = self.reads.values().flatten().map(|read| read.length);
        let pending = self.pending.values().map(|pending| pending.size);
        let streams = self.streams.values().flat_map(|s| &s.waiting).map(|timed| timed.packets.bytes());
        let (count, total) = reads.chain(pending).chain(streams).fold((0, bytes), |(n, sum), one| (n + 1, sum + one));
        if count >= MAX_WAITING || total > MAX_WAITING_BYTES { Err(Fault::TooMuch) } else { Ok(()) }
    }

    /// Matches waiting data with waiting reads. A read ends when it is full or the transfer is over.
    fn pump(&mut self, endpoint: u8) {
        let (Some(reads), Some(ready)) = (self.reads.get_mut(&endpoint), self.ready.get_mut(&endpoint)) else { return };
        while !reads.is_empty()
            && let Some(first) = ready.front_mut()
            && let Some(read) = reads.pop_front()
        {
            let Some(unread) = first else {
                ready.pop_front();
                (read.reply)(Err(Fault::Stall));
                continue;
            };
            let start = unread.done;
            unread.done = unread.data.len().min(start + read.length);
            let over = unread.done == unread.data.len();
            // saves a copy in the usual case
            let data = if start == 0 && over { std::mem::take(&mut unread.data) } else { unread.data[start..unread.done].to_vec() };
            (read.reply)(Ok(data));
            if over {
                ready.pop_front();
            }
        }
    }

    /// Ends the transfers that match, by endpoint and key. Returns how many there were.
    fn fail(&mut self, fault: Fault, matches: impl Fn(u8, u32) -> bool) -> usize {
        let mut count = 0;
        for (endpoint, reads) in &mut self.reads {
            for read in take_if(reads, |read| matches(*endpoint, read.key)) {
                (read.reply)(Err(fault));
                count += 1;
            }
        }
        let ids: Vec<u64> = self.pending.iter().filter(|(_, p)| matches(p.endpoint, p.key)).map(|(id, _)| *id).collect();
        for pending in ids.into_iter().filter_map(|id| self.pending.remove(&id)) {
            (pending.reply)(Err(fault));
            count += 1;
        }
        for (endpoint, schedule) in &mut self.streams {
            for timed in take_if(&mut schedule.waiting, |timed| matches(*endpoint, timed.key)) {
                (timed.reply)(Err(fault));
                count += 1;
            }
        }
        count
    }

    fn restart(&mut self) -> u64 {
        self.fail(Fault::Gone, |_, _| true);
        self.session += 1;
        self.configuration = 0;
        self.alternates.clear();
        self.ready.clear();
        self.streams.clear();
        self.session
    }
}

fn take_if<T>(queue: &mut VecDeque<T>, matches: impl Fn(&T) -> bool) -> Vec<T> {
    let (taken, left): (Vec<T>, VecDeque<T>) = {
        let mut taken = Vec::new();
        let left = queue
            .drain(..)
            .filter_map(|one| {
                if matches(&one) {
                    taken.push(one);
                    None
                } else {
                    Some(one)
                }
            })
            .collect();
        (taken, left)
    };
    *queue = left;
    taken
}

fn with_interface(slots: &mut [Slot], interface: u8) -> Option<&mut Slot> {
    if let [only] = slots {
        return Some(only);
    }
    slots.iter_mut().find(|slot| slot.interfaces.contains(&interface))
}

fn with_endpoint(slots: &mut [Slot], endpoint: u8) -> Option<&mut Slot> {
    if let [only] = slots {
        return Some(only);
    }
    slots.iter_mut().find(|slot| slot.endpoints.contains(&endpoint))
}

fn for_request<'a>(slots: &'a mut [Slot], setup: &Setup) -> Option<&'a mut Slot> {
    if slots.len() == 1 {
        return slots.first_mut();
    }
    if let Some(at) = slots.iter().position(|slot| slot.function.claims(setup)) {
        return slots.get_mut(at);
    }
    let [low, _] = setup.index.to_le_bytes();
    match setup.request_type & 0x1f {
        1 => with_interface(slots, low),
        2 => with_endpoint(slots, low),
        _ => None,
    }
}

fn receive(slots: &mut [Slot], transfer: Received) {
    if let Some(slot) = with_endpoint(slots, transfer.endpoint) {
        slot.function.received(transfer);
    }
}
