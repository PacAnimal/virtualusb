//! USB/IP, which Linux speaks: <https://docs.kernel.org/usb/usbip_protocol.html>. Numbers are big-endian.

use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::MAX_TRANSFER;
use crate::descriptors::{Speed, Transfer};
use crate::function::Setup;
use crate::outbox::{CloseOnDrop, Outbox};
use crate::port::{Fault, Packets, Port, Stream};
use crate::server::{Hub, Protocol};

const VERSION: u16 = 0x0111;
const LIST: u16 = 0x8005;
const LISTED: u16 = 0x0005;
const IMPORT: u16 = 0x8003;
const IMPORTED: u16 = 0x0003;

const SUBMIT: u32 = 1;
const UNLINK: u32 = 2;
const SUBMITTED: u32 = 3;
const UNLINKED: u32 = 4;

/// What a cancelled transfer ends with.
const ECONNRESET: i32 = -104;
const EOVERFLOW: i32 = -75;

/// The most that Linux puts in one transfer.
const MAX_PACKETS: usize = 1024;

/// For saying what it wants, and for reading what it asked for.
const PATIENCE: Duration = Duration::from_secs(20);

/// All devices are on this bus.
const BUS: u32 = 1;

/// Each connection either asks for the list or uses one device, and ends with it.
pub(crate) struct UsbIp;

impl Protocol for UsbIp {
    fn serve(&self, hub: &Hub, id: u64, stream: &TcpStream) {
        // an error is the end of the connection, and nobody is left to tell
        let _ = serve(hub, id, stream);
    }

    fn removed(&self, hub: &Hub, _port: &Port, owner: Option<u64>) {
        if let Some(owner) = owner {
            hub.disconnect(owner);
        }
    }
}

fn serve(hub: &Hub, id: u64, stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    let mut from = BufReader::new(stream);
    let mut to = stream;
    let [_, _, high, low, ..] = read::<8>(&mut from)?;
    match u16::from_be_bytes([high, low]) {
        LIST => {
            let ports = hub.ports();
            let mut out = [&header(LISTED, 0)[..], &(ports.len() as u32).to_be_bytes()].concat();
            for port in ports {
                out.extend(about(&port));
                port.descriptors.interface_classes().for_each(|[class, subclass, protocol]| out.extend([class, subclass, protocol, 0]));
            }
            to.write_all(&out)
        }
        IMPORT => {
            let name = read::<32>(&mut from)?;
            let name = name.split(|b| *b == 0).next().unwrap_or_default();
            let port = hub.ports().into_iter().find(|port| bus_id(port).as_bytes() == name);
            let Some(port) = port.filter(|port| port.attach(id)) else {
                return to.write_all(&header(IMPORTED, 1));
            };
            to.write_all(&[&header(IMPORTED, 0)[..], &about(&port)].concat())?;
            // from here on, silence only means that nothing happens
            stream.set_read_timeout(None)?;
            converse(&port, &mut from, stream)
        }
        _ => Ok(()),
    }
}

fn converse(port: &Arc<Port>, from: &mut impl Read, stream: &TcpStream) -> io::Result<()> {
    let outbox = Arc::new(Outbox::default());
    thread::scope(|scope| {
        let _end = CloseOnDrop(&outbox);
        thread::Builder::new().spawn_scoped(scope, || outbox.write_to(stream, PATIENCE, || None))?;
        loop {
            command(port, from, &outbox)?;
            outbox.wait_for_room();
        }
    })
}

fn command(port: &Arc<Port>, from: &mut impl Read, outbox: &Arc<Outbox>) -> io::Result<()> {
    let head = read::<48>(from)?;
    let word = |at: usize| u32::from_be_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    let (kind, number, is_in, endpoint) = (word(0), word(4), word(12) == 1, word(16));
    if kind == UNLINK {
        // a transfer that is cancelled gets no answer of its own
        let status = if port.cancel(word(20)) { ECONNRESET } else { 0 };
        outbox.send(answer(UNLINKED, number, &[status as u32, 0, 0, 0, 0]));
        return Ok(());
    }
    if kind != SUBMIT || endpoint > 15 {
        return Err(invalid("unknown command"));
    }
    let length = word(24) as usize;
    if length > MAX_TRANSFER {
        return Err(invalid("a transfer larger than any computer makes"));
    }
    let address = endpoint as u8 | if is_in { 0x80 } else { 0 };
    let isochronous = port.endpoint(address).is_some_and(|e| e.transfer == Transfer::Isochronous);
    let data = if is_in { Vec::new() } else { read_many(from, length)? };
    if isochronous {
        let count = word(32) as usize;
        if count > MAX_PACKETS {
            return Err(invalid("more packets than any computer sends"));
        }
        let table = read_many(from, 16 * count)?;
        let packets = table.as_chunks::<16>().0.iter().map(|d| {
            let [offset, size] = [0, 4].map(|at| u32::from_be_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]));
            (offset, size)
        });
        return stream_command(port, number, address, length, &data, packets.collect(), outbox);
    }
    let outbox = outbox.clone();
    let reply = Box::new(move |result: Result<Vec<u8>, Fault>| {
        let (status, data) = match result {
            Ok(data) => (0, data),
            // answered by UNLINKED
            Err(Fault::Aborted) => return,
            Err(fault) => (fault.errno(), Vec::new()),
        };
        let actual = if is_in || status != 0 { data.len() } else { length };
        let mut out = answer(SUBMITTED, number, &[status as u32, actual as u32, 0, u32::MAX, 0]);
        out.extend(data);
        outbox.send(out);
    });
    match address & 0x7f {
        0 => {
            let setup = Setup::parse(head[40..48].try_into().expect("eight bytes"));
            port.control(number, setup, data, reply);
        }
        _ if is_in => port.read(number, address, length, reply),
        _ => port.write(number, address, data, reply),
    }
    Ok(())
}

/// `packets` are where in the data each one goes, and how much of it.
fn stream_command(
    port: &Arc<Port>,
    number: u32,
    endpoint: u8,
    length: usize,
    data: &[u8],
    packets: Vec<(u32, u32)>,
    outbox: &Arc<Outbox>,
) -> io::Result<()> {
    let is_in = endpoint & 0x80 != 0;
    let ranges = packets.iter().map(|(offset, size)| {
        let (start, size) = (*offset as usize, *size as usize);
        start.checked_add(size).filter(|end| *end <= length).map(|end| start..end)
    });
    let ranges: Vec<_> = ranges.collect::<Option<_>>().ok_or_else(|| invalid("a packet outside the data"))?;
    let request = if is_in {
        // each has its own part of the data, so this cannot add up to more
        if ranges.iter().map(ExactSizeIterator::len).sum::<usize>() > length {
            return Err(invalid("packets that overlap"));
        }
        Packets::In(ranges.iter().map(ExactSizeIterator::len).collect())
    } else {
        Packets::Out(ranges.into_iter().map(|range| data[range].to_vec()).collect())
    };
    let outbox = outbox.clone();
    let reply = move |result: Result<Stream, Fault>| {
        let stream = match result {
            Ok(stream) => stream,
            Err(Fault::Aborted) => return,
            Err(fault) => {
                // it wants the packets back even so
                let mut out = answer(SUBMITTED, number, &[fault.errno() as u32, 0, 0, packets.len() as u32, packets.len() as u32]);
                for (offset, size) in packets {
                    [offset, size, 0, fault.errno() as u32].iter().for_each(|n| out.extend(n.to_be_bytes()));
                }
                outbox.send(out);
                return;
            }
        };
        let actual: usize = stream.packets.iter().map(|p| p.actual).sum();
        let errors = stream.packets.iter().filter(|p| p.overflow).count();
        let mut out = answer(SUBMITTED, number, &[0, actual as u32, stream.frame, packets.len() as u32, errors as u32]);
        stream.packets.iter().for_each(|p| out.extend(&p.data));
        for ((offset, size), packet) in packets.into_iter().zip(&stream.packets) {
            let status = if packet.overflow { EOVERFLOW } else { 0 };
            [offset, size, packet.actual as u32, status as u32].iter().for_each(|n| out.extend(n.to_be_bytes()));
        }
        outbox.send(out);
    };
    port.stream(number, endpoint, request, Box::new(reply));
    Ok(())
}

fn header(code: u16, status: u32) -> [u8; 8] {
    let [[a, b], [c, d]] = [VERSION, code].map(u16::to_be_bytes);
    let [e, f, g, h] = status.to_be_bytes();
    [a, b, c, d, e, f, g, h]
}

/// The 48 bytes that open an answer. The device, direction and endpoint are left at zero, as Linux knows them.
fn answer(kind: u32, number: u32, fields: &[u32]) -> Vec<u8> {
    let mut out: Vec<u8> = [kind, number, 0, 0, 0].iter().chain(fields).flat_map(|n| n.to_be_bytes()).collect();
    out.resize(48, 0);
    out
}

fn bus_id(port: &Port) -> String {
    format!("{BUS}-{}", port.address)
}

/// The device, as lists and imports give it.
fn about(port: &Port) -> Vec<u8> {
    let d = &port.descriptors;
    let id = bus_id(port);
    let mut out = Vec::with_capacity(312);
    out.extend(format!("/sys/devices/virtualusb/{id}").bytes());
    out.resize(256, 0);
    out.extend(id.bytes());
    out.resize(256 + 32, 0);
    let speed = match d.speed {
        Speed::Low => 1,
        Speed::Full => 2,
        Speed::High => 3,
    };
    [BUS, port.address, speed].iter().for_each(|n: &u32| out.extend(n.to_be_bytes()));
    // vendor, product and release, which descriptors have little-endian
    d.device[8..14].as_chunks::<2>().0.iter().for_each(|[low, high]| out.extend([high, low]));
    // class, subclass, protocol
    out.extend(&d.device[4..7]);
    out.extend([d.configuration[5], d.device[17], d.configuration[4]]);
    out
}

fn read<const N: usize>(from: &mut impl Read) -> io::Result<[u8; N]> {
    let mut out = [0; N];
    from.read_exact(&mut out)?;
    Ok(out)
}

fn read_many(from: &mut impl Read, length: usize) -> io::Result<Vec<u8>> {
    let mut out = vec![0; length];
    from.read_exact(&mut out)?;
    Ok(out)
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}
