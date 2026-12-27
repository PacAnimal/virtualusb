//! The wire format, described in PROTOCOL.md.

use std::io::{self, Read};

const HEADER: usize = 33;
/// The largest message the original server accepts.
const MAX_MESSAGE: usize = 0x320_0000;

pub mod kind {
    pub const HELLO: u8 = 0x00;
    pub const SERVER_INFO: u8 = 0x01;
    pub const UNBOUND: u8 = 0x07;
    pub const LIST: u8 = 0x09;
    pub const PING: u8 = 0x0a;
    pub const PONG: u8 = 0x0b;
    pub const KEEPALIVE: u8 = 0x0c;
    pub const CONTROL: u8 = 0x0d;
    pub const CONTROL_DONE: u8 = 0x0e;
    pub const KEEPALIVE_ECHO: u8 = 0x0f;
    pub const DEVICE: u8 = 0x10;
    pub const TRANSFER: u8 = 0x12;
    pub const TRANSFER_DONE: u8 = 0x13;
    pub const PORT_STATUS: u8 = 0x14;
    pub const PORT_STATUS_DONE: u8 = 0x15;
    pub const RESET: u8 = 0x16;
    pub const RESET_DONE: u8 = 0x17;
    pub const BIND: u8 = 0x19;
    pub const CLEAR_HALT: u8 = 0x1a;
    pub const CLEAR_HALT_DONE: u8 = 0x1b;
    pub const RESET_ENDPOINT: u8 = 0x1c;
    pub const RESET_ENDPOINT_DONE: u8 = 0x1d;
    pub const ABORT: u8 = 0x1e;
    pub const ABORT_DONE: u8 = 0x1f;
    pub const ABORT_AND_RESET_DONE: u8 = 0x20;
    pub const UNBIND: u8 = 0x23;
    /// ISOCHRONOUS as an older server knows it, whose answers are never packed.
    pub const OLD_ISOCHRONOUS: u8 = 0x24;
    pub const ISOCHRONOUS_DONE: u8 = 0x25;
    pub const BOUND: u8 = 0x27;
    pub const ABORT_AND_RESET: u8 = 0x32;
    pub const RESET_AND_CONFIGURE: u8 = 0x33;
    /// TRANSFER with a USB 3 stream number.
    pub const STREAM_TRANSFER: u8 = 0x4a;
    /// ISOCHRONOUS_DONE with only the data there is.
    pub const ISOCHRONOUS_PACKED: u8 = 0x4c;
    pub const ISOCHRONOUS: u8 = 0x4d;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub kind: u8,
    /// Chosen by the client. Replies carry it back unchanged.
    pub tag: [u8; 20],
    pub address: u32,
    pub payload: Vec<u8>,
}

impl Message {
    pub fn new(kind: u8, address: u32, payload: Vec<u8>) -> Self {
        Self { kind, tag: [0; 20], address, payload }
    }

    pub fn reply(&self, kind: u8, payload: Vec<u8>) -> Self {
        Self { kind, tag: self.tag, address: self.address, payload }
    }

    pub fn u32(&self, at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(self.payload.get(at..at + 4)?.try_into().ok()?))
    }

    pub fn read(from: &mut impl Read) -> io::Result<Self> {
        let mut prefix = [0; 8];
        from.read_exact(&mut prefix)?;
        let [packed, real] = [0, 4].map(|at| u32::from_le_bytes(prefix[at..at + 4].try_into().unwrap()) as usize);
        if packed > MAX_MESSAGE || !(HEADER..=MAX_MESSAGE).contains(&real) {
            return Err(invalid("message size out of range"));
        }
        let mut body = vec![0; if packed == 0 { real } else { packed }];
        from.read_exact(&mut body)?;
        if packed != 0 {
            body = lz4_flex::block::decompress(&body, real).map_err(|_| invalid("bad compression"))?;
        }
        if body.len() < HEADER {
            return Err(invalid("a message shorter than its header"));
        }
        let length = body.get(29..HEADER).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
        if length != body.len().checked_sub(HEADER) {
            return Err(invalid("payload size does not match the message"));
        }
        Ok(Self {
            kind: body[0],
            tag: body[5..25].try_into().unwrap(),
            address: u32::from_le_bytes(body[25..29].try_into().unwrap()),
            payload: body.split_off(HEADER),
        })
    }

    pub fn bytes(&self) -> Vec<u8> {
        let size = HEADER + self.payload.len();
        let mut out = Vec::with_capacity(8 + size);
        out.extend(0u32.to_le_bytes());
        out.extend((size as u32).to_le_bytes());
        out.push(self.kind);
        out.extend([0; 4]);
        out.extend(self.tag);
        out.extend(self.address.to_le_bytes());
        out.extend((self.payload.len() as u32).to_le_bytes());
        out.extend(&self.payload);
        out
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// A fixed-size payload, filled in field by field at offsets counted from the start of the payload.
pub struct Fields(Vec<u8>);

impl Fields {
    pub fn new(size: usize) -> Self {
        Self(vec![0; size])
    }

    pub fn put(mut self, at: usize, bytes: &[u8]) -> Self {
        self.0[at..at + bytes.len()].copy_from_slice(bytes);
        self
    }

    /// A zero-terminated string in a field of `size` bytes, cut at a character boundary.
    pub fn text(self, at: usize, size: usize, text: &str) -> Self {
        let end = (0..size).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0).min(text.len());
        self.put(at, &text.as_bytes()[..end])
    }

    pub fn done(self) -> Vec<u8> {
        self.0
    }
}

/// Reads a zero-terminated string from a fixed-size field.
pub fn text(payload: &[u8], at: usize, size: usize) -> String {
    let field = payload.get(at..(at + size).min(payload.len())).unwrap_or_default();
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}
