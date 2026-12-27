use std::collections::{HashMap, HashSet};
use std::io;
use std::time::Duration;

use crate::function::Function;

const DEVICE: u8 = 1;
const CONFIGURATION: u8 = 2;
const STRING: u8 = 3;
const INTERFACE: u8 = 4;
const ENDPOINT: u8 = 5;
const ASSOCIATION: u8 = 11;
const ENGLISH: u16 = 0x0409;
/// The request's value.
const OBJECT_STORE: u16 = 0x0f00;

/// The most that fits in the length a string descriptor gives, in UTF-16 units.
const MAX_STRING: usize = 126;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Speed {
    /// 1.5 Mbit/s. Control and interrupt transfers only.
    Low = 0,
    /// 12 Mbit/s.
    Full = 1,
    /// 480 Mbit/s.
    High = 2,
}

/// The way data goes, as seen from the computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// To the computer.
    In,
    /// From the computer.
    Out,
}

/// The kinds of endpoint, besides endpoint 0. The numbers are those in endpoint descriptors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Transfer {
    /// A packet at a steady pace, with no resending: sound and pictures.
    Isochronous = 1,
    /// Any amount, as fast as it goes.
    Bulk = 2,
    /// Small amounts, asked for at a steady pace.
    Interrupt = 3,
}

/// A device to plug in: who it is, and the functions it has.
///
/// One function makes an ordinary device, and more make a composite one. Interface numbers, endpoint addresses and
/// the descriptors that tie functions together are worked out here.
pub struct Device {
    speed: Speed,
    vendor: u16,
    product: u16,
    release: u16,
    usb: Option<u16>,
    power: u8,
    strings: Vec<String>,
    extra: Vec<Extra>,
    functions: Vec<Box<dyn Function>>,
    /// Device and configuration descriptors to use as they are.
    recorded: Option<(Vec<u8>, Vec<u8>)>,
}

/// A descriptor the computer asks for by itself: the request's `value` (type << 8 | number) and `index`, and the bytes.
type Extra = (u16, u16, Vec<u8>);

impl Device {
    /// A full-speed device, without a function yet. `names` are the manufacturer, product and serial number.
    pub fn new(vendor: u16, product: u16, names: [&str; 3]) -> Self {
        Self {
            speed: Speed::Full,
            vendor,
            product,
            release: 0x0100,
            usb: None,
            power: 50,
            strings: names.map(String::from).to_vec(),
            extra: Vec::new(),
            functions: Vec::new(),
            recorded: None,
        }
    }

    /// A device with exactly these descriptors, such as those recorded from a real one. `configuration` is the whole
    /// configuration descriptor, with interfaces and endpoints. `strings` are numbered from 1.
    ///
    /// The function gets all data, and every request but the standard ones, which are answered from the descriptors.
    /// It is not asked to describe itself, and there can be no other.
    pub fn from_descriptors(device: &[u8], configuration: &[u8], strings: &[&str], function: impl Function) -> Self {
        let mut new = Self::new(0, 0, [""; 3]);
        new.strings = strings.iter().map(|s| String::from(*s)).collect();
        new.recorded = Some((device.to_vec(), configuration.to_vec()));
        new.function(function)
    }

    /// Adds a function.
    pub fn function(mut self, function: impl Function) -> Self {
        self.functions.push(Box::new(function));
        self
    }

    pub fn speed(mut self, speed: Speed) -> Self {
        self.speed = speed;
        self
    }

    /// The device's own version, in decimal digits: 0x0123 is 1.23.
    pub fn release(mut self, release: u16) -> Self {
        self.release = release;
        self
    }

    /// The version of USB the device says it follows, 2.0 unless told otherwise. Computers ask for a binary object store
    /// from 2.1, so having one makes it that.
    pub fn usb_version(mut self, version: u16) -> Self {
        self.usb = Some(version);
        self
    }

    /// The most current the device says it draws, up to 500 mA.
    pub fn power(mut self, milliamperes: u16) -> Self {
        self.power = (milliamperes.min(500) / 2) as u8;
        self
    }

    /// Answers a request for a descriptor of the device that nothing else here covers, such as Microsoft's
    /// or a binary object store (0x0f00). `value` is the descriptor's type << 8 | its number.
    pub fn descriptor(mut self, value: u16, index: u16, bytes: &[u8]) -> Self {
        self.extra.push((value, index, bytes.to_vec()));
        self
    }

    pub(crate) fn build(self) -> io::Result<(Descriptors, Vec<Slot>)> {
        if let Some((device, configuration)) = self.recorded {
            let device = device.try_into().map_err(|_| invalid("a device descriptor is 18 bytes"))?;
            if self.functions.len() != 1 {
                return Err(invalid("recorded descriptors belong to a single function"));
            }
            let slots = self.functions.into_iter().map(|function| Slot { function, interfaces: Vec::new(), endpoints: Vec::new() });
            let slots = slots.collect();
            return Ok((Descriptors::new(self.speed, device, configuration, self.strings, self.extra)?, slots));
        }
        let mut layout = Layout {
            speed: self.speed,
            strings: self.strings,
            extra: self.extra,
            bytes: Vec::new(),
            association: None,
            interfaces: 0,
            current: Vec::new(),
            endpoints: [0; 2],
            used: Vec::new(),
            open: None,
            shared: Vec::new(),
            present: Vec::new(),
            error: None,
        };
        let mut slots = Vec::new();
        let mut associated = false;
        for mut function in self.functions {
            let (first, start) = (layout.interfaces, layout.bytes.len());
            (layout.association, layout.used, layout.open) = (None, Vec::new(), None);
            function.describe(&mut layout);
            let count = layout.interfaces - first;
            if count == 0 {
                return Err(invalid("a function without interfaces"));
            }
            // several interfaces are one function only when told so
            if count > 1 {
                let own = &layout.bytes[start..];
                let [class, subclass, protocol] = layout.association.unwrap_or_else(|| interface_class(own));
                let association = [8, ASSOCIATION, first as u8, count as u8, class, subclass, protocol, 0];
                layout.bytes.splice(start..start, association);
                associated = true;
            }
            let interfaces = (first..layout.interfaces).map(|i| i as u8).collect();
            slots.push(Slot { function, interfaces, endpoints: std::mem::take(&mut layout.used) });
        }
        if let Some(error) = layout.error {
            return Err(invalid(error));
        }
        let total = u16::try_from(9 + layout.bytes.len()).map_err(|_| invalid("more descriptors than a configuration holds"))?;
        let [total, vendor, product, release] = [total, self.vendor, self.product, self.release].map(u16::to_le_bytes);
        let class = if associated { [0xef, 2, 1] } else { [0; 3] };
        let configuration =
            [&[9, CONFIGURATION, total[0], total[1], layout.interfaces as u8, 1, 0, 0x80, self.power], &layout.bytes[..]].concat();
        let has_object_store = layout.extra.iter().any(|(value, ..)| *value == OBJECT_STORE);
        let usb = self.usb.unwrap_or(if has_object_store { 0x0201 } else { 0x0200 }).to_le_bytes();
        let packet = if self.speed == Speed::Low { 8 } else { 64 };
        let device = [
            &[18, DEVICE, usb[0], usb[1]][..],
            &class,
            &[packet],
            &vendor,
            &product,
            &release,
            // the strings' numbers, and one configuration
            &[1, 2, 3, 1],
        ]
        .concat();
        let device = device.try_into().expect("adds up to 18 bytes");
        Ok((Descriptors::new(self.speed, device, configuration, layout.strings, layout.extra)?, slots))
    }
}

/// A function and what it has been given.
pub(crate) struct Slot {
    pub function: Box<dyn Function>,
    pub interfaces: Vec<u8>,
    pub endpoints: Vec<u8>,
}

/// Where a [`Function`] lists its interfaces and endpoints, in order. Each call adds a descriptor.
pub struct Layout {
    speed: Speed,
    strings: Vec<String>,
    extra: Vec<Extra>,
    bytes: Vec<u8>,
    association: Option<[u8; 3]>,
    /// How many there are.
    interfaces: usize,
    /// The interface descriptor that endpoints go to.
    current: Vec<u8>,
    /// The last number given out, per direction.
    endpoints: [u8; 2],
    /// Addresses the current function has been given.
    used: Vec<u8>,
    /// Where the interface descriptor is, so its endpoints can be counted. None until the function adds one.
    open: Option<usize>,
    /// Addresses in any setting of the current interface.
    shared: Vec<u8>,
    /// Addresses in the current setting.
    present: Vec<u8>,
    /// The first thing that went wrong. Reported when the device is plugged in, so that describing stays simple.
    error: Option<&'static str>,
}

impl Layout {
    pub fn speed(&self) -> Speed {
        self.speed
    }

    /// Starts an interface and returns its number. Those of one function are numbered one after the other.
    pub fn interface(&mut self, class: u8, subclass: u8, protocol: u8) -> u8 {
        if self.interfaces == 255 {
            self.fail("more than 255 interfaces");
            return 0;
        }
        let number = self.interfaces as u8;
        self.interfaces += 1;
        self.shared.clear();
        self.open(vec![9, INTERFACE, number, 0, 0, class, subclass, protocol, 0]);
        number
    }

    /// Starts another setting of the same interface, for the computer to choose. Returns its number, from 1.
    /// Endpoints added after this belong to the new setting.
    pub fn alternate(&mut self) -> u8 {
        if self.open.is_none() || self.current[3] == 255 {
            self.fail("an alternate setting of no interface, or too many");
            return 0;
        }
        let mut next = self.current.clone();
        next[3] += 1;
        let number = next[3];
        self.open(next);
        number
    }

    fn open(&mut self, interface: Vec<u8>) {
        self.open = Some(self.bytes.len());
        self.present.clear();
        self.bytes.extend(&interface);
        self.current = interface;
    }

    /// Names the current setting of the current interface. Some drivers go by it.
    pub fn name(&mut self, text: &str) {
        let Some(open) = self.open else { return self.fail("a name for no interface") };
        let number = self.string(text);
        self.bytes[open + 8] = number;
        self.current[8] = number;
    }

    /// Adds a class-specific descriptor. `body` is all but the length, which goes in front.
    pub fn descriptor(&mut self, body: &[u8]) {
        if body.is_empty() || body.len() > 254 {
            return self.fail("a descriptor is 2 to 255 bytes long");
        }
        self.bytes.push(body.len() as u8 + 1);
        self.bytes.extend(body);
    }

    /// Answers requests for a class descriptor of the current interface, such as type 0x22, a HID report descriptor.
    pub fn on_request(&mut self, kind: u8, bytes: &[u8]) {
        if self.open.is_none() {
            return self.fail("a descriptor of no interface");
        }
        self.extra.push((u16::from(kind) << 8, u16::from(self.current[2]), bytes.to_vec()));
    }

    /// The class of the function as a whole, for one with several interfaces. The first interface's when not given.
    pub fn association(&mut self, class: u8, subclass: u8, protocol: u8) {
        self.association = Some([class, subclass, protocol]);
    }

    /// Adds a string, and returns the number to refer to it by.
    pub fn string(&mut self, text: &str) -> u8 {
        if self.strings.len() == 255 {
            self.fail("more than 255 strings");
            return 0;
        }
        self.strings.push(text.into());
        self.strings.len() as u8
    }

    pub fn bulk_in(&mut self) -> u8 {
        self.endpoint(Direction::In, Transfer::Bulk as u8, self.bulk_size(), 0, &[])
    }

    pub fn bulk_out(&mut self) -> u8 {
        self.endpoint(Direction::Out, Transfer::Bulk as u8, self.bulk_size(), 0, &[])
    }

    /// Packets of up to `size` bytes, asked for at least this often.
    pub fn interrupt_in(&mut self, size: u16, every: Duration) -> u8 {
        self.endpoint(Direction::In, Transfer::Interrupt as u8, size, self.interval(every), &[])
    }

    /// Packets of up to `size` bytes, sent at most this often.
    pub fn interrupt_out(&mut self, size: u16, every: Duration) -> u8 {
        self.endpoint(Direction::Out, Transfer::Interrupt as u8, size, self.interval(every), &[])
    }

    /// One packet of up to `size` bytes every millisecond.
    pub fn isochronous_in(&mut self, size: u16) -> u8 {
        self.endpoint(Direction::In, ASYNCHRONOUS | Transfer::Isochronous as u8, size, self.every_millisecond(), &[])
    }

    /// One packet of up to `size` bytes every millisecond.
    pub fn isochronous_out(&mut self, size: u16) -> u8 {
        self.endpoint(Direction::Out, ADAPTIVE | Transfer::Isochronous as u8, size, self.every_millisecond(), &[])
    }

    /// The `interval` that means once a millisecond for an isochronous endpoint.
    pub fn every_millisecond(&self) -> u8 {
        if self.speed == Speed::High { 4 } else { 1 }
    }

    /// Adds an endpoint and returns its address, for when the others do not fit. The arguments are the fields of its
    /// descriptor, and `more` follows them.
    pub fn endpoint(&mut self, direction: Direction, attributes: u8, size: u16, interval: u8, more: &[u8]) -> u8 {
        let last = self.endpoints[usize::from(direction == Direction::In)];
        if last == 15 {
            return self.fail_endpoint("more than 15 endpoints in one direction");
        }
        let address = self.next_endpoint(direction);
        if self.add_endpoint(address, attributes, size, interval, more) {
            self.endpoints[usize::from(direction == Direction::In)] = last + 1;
            self.shared.push(address);
            self.used.push(address);
        }
        address
    }

    /// Adds an endpoint of another setting of this interface to the current one, under the same address. It may differ in
    /// all but the direction: cameras have one endpoint in several sizes.
    pub fn same_endpoint(&mut self, address: u8, attributes: u8, size: u16, interval: u8, more: &[u8]) {
        if !self.shared.contains(&address) || self.present.contains(&address) {
            return self.fail("an endpoint that no other setting has, or that this one has already");
        }
        self.add_endpoint(address, attributes, size, interval, more);
    }

    fn add_endpoint(&mut self, address: u8, attributes: u8, size: u16, interval: u8, more: &[u8]) -> bool {
        let Some(open) = self.open else {
            self.fail("an endpoint of no interface");
            return false;
        };
        if attributes & 3 == 0 {
            return self.refuse("control endpoints other than 0 are not supported");
        }
        let limit = match (attributes & 3, self.speed) {
            (3, Speed::Low) => 8,
            (_, Speed::Low) => return self.refuse("low speed has control and interrupt endpoints only"),
            (1, Speed::Full) => 1023,
            (_, Speed::Full) => 64,
            (2, Speed::High) => 512,
            (_, Speed::High) => 1024,
        };
        // more packets in one go, at high speed
        let packet = if self.speed == Speed::High { size & 0x7ff } else { size };
        if packet > limit || more.len() > 200 {
            return self.refuse("a larger endpoint than the speed allows");
        }
        let size = size.to_le_bytes();
        self.bytes.extend([7 + more.len() as u8, ENDPOINT, address, attributes, size[0], size[1], interval]);
        self.bytes.extend(more);
        self.bytes[open + 4] += 1;
        self.present.push(address);
        true
    }

    fn refuse(&mut self, error: &'static str) -> bool {
        self.fail(error);
        false
    }

    /// The address that the next endpoint in this direction will get, for descriptors that come before it.
    pub fn next_endpoint(&self, direction: Direction) -> u8 {
        let number = self.endpoints[usize::from(direction == Direction::In)] + 1;
        number | if direction == Direction::In { 0x80 } else { 0 }
    }

    fn bulk_size(&self) -> u16 {
        if self.speed == Speed::High { 512 } else { 64 }
    }

    /// Milliseconds, or at high speed a power of two in units of 125 µs. Rounded down, so as not to be late.
    fn interval(&self, every: Duration) -> u8 {
        match self.speed {
            Speed::High => (every.as_micros() / 125).max(1).ilog2().min(15) as u8 + 1,
            _ => every.as_millis().clamp(1, 255) as u8,
        }
    }

    /// Refuses to be part of a device, for a function that cannot work as it was made. Plugging it in fails with this message.
    pub fn fail(&mut self, error: &'static str) {
        self.error.get_or_insert(error);
    }

    fn fail_endpoint(&mut self, error: &'static str) -> u8 {
        self.fail(error);
        0
    }
}

/// How an isochronous endpoint keeps time: by its own clock, or by the computer's.
const ASYNCHRONOUS: u8 = 1 << 2;
const ADAPTIVE: u8 = 2 << 2;

/// Everything a device says about itself.
#[derive(Debug)]
pub(crate) struct Descriptors {
    pub speed: Speed,
    /// The device descriptor.
    pub device: [u8; 18],
    /// The configuration descriptor, followed by its interfaces and endpoints.
    pub configuration: Vec<u8>,
    /// Numbered from 1, as the other descriptors refer to them.
    strings: Vec<String>,
    extra: Vec<Extra>,
    /// By address and setting.
    endpoints: HashMap<(u8, u8), Endpoint>,
    settings: HashSet<(u8, u8)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub transfer: Transfer,
    pub interface: u8,
    /// The time between two packets.
    pub interval: Duration,
}

impl Descriptors {
    fn new(speed: Speed, device: [u8; 18], configuration: Vec<u8>, strings: Vec<String>, extra: Vec<Extra>) -> io::Result<Self> {
        if device[..2] != [18, DEVICE] || device[17] != 1 {
            return Err(invalid("not a device descriptor with one configuration"));
        }
        let total = configuration.get(2..4).map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])));
        if configuration.len() < 9 || configuration[..2] != [9, CONFIGURATION] || total != Some(configuration.len()) {
            return Err(invalid("not a whole configuration descriptor"));
        }
        if walk(&configuration).map(<[u8]>::len).sum::<usize>() != configuration.len() {
            return Err(invalid("a descriptor with a wrong length"));
        }
        let (mut endpoints, mut settings, mut interface) = (HashMap::new(), HashSet::new(), (0, 0));
        for d in walk(&configuration) {
            match d[1] {
                INTERFACE if d.len() >= 9 => {
                    interface = (d[2], d[3]);
                    settings.insert(interface);
                }
                ENDPOINT if d.len() >= 7 => {
                    let transfer = match d[3] & 3 {
                        1 => Transfer::Isochronous,
                        2 => Transfer::Bulk,
                        3 => Transfer::Interrupt,
                        _ => return Err(invalid("control endpoints other than 0 are not supported")),
                    };
                    let unit = if speed == Speed::High { Duration::from_micros(125) } else { Duration::from_millis(1) };
                    let interval = unit * (1 << (d[6].clamp(1, 16) - 1));
                    endpoints.insert((d[2], interface.1), Endpoint { transfer, interface: interface.0, interval });
                }
                INTERFACE | ENDPOINT => return Err(invalid("a descriptor that is too short")),
                _ => {}
            }
        }
        if settings.is_empty() {
            return Err(invalid("a device without interfaces"));
        }
        Ok(Self { speed, device, configuration, strings, extra, endpoints, settings })
    }

    /// As it is in the setting that `setting` gives for its interface, or in the first that has it.
    pub fn endpoint(&self, address: u8, setting: impl Fn(u8) -> u8) -> Option<Endpoint> {
        let any = (0..=255).find_map(|setting| self.endpoints.get(&(address, setting)))?;
        Some(*self.endpoints.get(&(address, setting(any.interface))).unwrap_or(any))
    }

    pub fn has_endpoint(&self, address: u8) -> bool {
        self.endpoints.keys().any(|(other, _)| *other == address)
    }

    pub fn has_isochronous(&self) -> bool {
        self.endpoints.values().any(|e| e.transfer == Transfer::Isochronous)
    }

    /// Of the endpoints that belong to an interface, in any setting.
    pub fn addresses(&self, interface: u8) -> impl Iterator<Item = u8> {
        self.endpoints.iter().filter(move |(_, e)| e.interface == interface).map(|((address, _), _)| *address)
    }

    pub fn has_setting(&self, interface: u8, alternate: u8) -> bool {
        self.settings.contains(&(interface, alternate))
    }

    pub fn manufacturer(&self) -> &str {
        self.string(self.device[14])
    }

    pub fn product(&self) -> &str {
        self.string(self.device[15])
    }

    pub fn serial(&self) -> &str {
        self.string(self.device[16])
    }

    fn string(&self, number: u8) -> &str {
        number.checked_sub(1).and_then(|i| self.strings.get(usize::from(i))).map_or("", String::as_str)
    }

    /// Class, subclass and protocol of each interface, as it starts out.
    pub fn interface_classes(&self) -> impl Iterator<Item = [u8; 3]> {
        walk(&self.configuration).filter(|d| d[1] == INTERFACE && d[3] == 0).map(|d| [d[5], d[6], d[7]])
    }

    pub fn find(&self, value: u16, index: u16) -> Option<Vec<u8>> {
        if let Some((.., bytes)) = self.extra.iter().find(|(v, i, _)| (*v, *i) == (value, index)) {
            return Some(bytes.clone());
        }
        let [number, kind] = value.to_le_bytes();
        match (kind, number) {
            (DEVICE, 0) => Some(self.device.to_vec()),
            (CONFIGURATION, 0) => Some(self.configuration.clone()),
            (STRING, 0) => Some([&[4, STRING], &ENGLISH.to_le_bytes()[..]].concat()),
            (STRING, _) => {
                let text = self.strings.get(usize::from(number) - 1)?;
                let units: Vec<u16> = text.encode_utf16().take(MAX_STRING).collect();
                let bytes = units.iter().flat_map(|unit| unit.to_le_bytes());
                Some([2 + 2 * units.len() as u8, STRING].into_iter().chain(bytes).collect())
            }
            _ => None,
        }
    }
}

/// Class, subclass and protocol of the first interface.
fn interface_class(descriptors: &[u8]) -> [u8; 3] {
    walk(descriptors).find(|d| d[1] == INTERFACE).map_or([0; 3], |d| [d[5], d[6], d[7]])
}

/// Walks a run of descriptors, each starting with its own length. Stops at a malformed one.
fn walk(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let length = usize::from(*bytes.first()?);
        if length < 2 || length > bytes.len() {
            return None;
        }
        let (one, rest) = bytes.split_at(length);
        bytes = rest;
        Some(one)
    })
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what)
}
