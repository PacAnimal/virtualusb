//! USB devices made of code. Put a [`Function`] in a [`Device`], plug it into a [`Server`], and a computer sees it as
//! if it were real hardware: a Mac through the VirtualHere client, and Linux by itself, over USB/IP.
//!
//! ```no_run
//! use virtualusb::class::hid;
//! use virtualusb::{Device, Server};
//!
//! # fn main() -> std::io::Result<()> {
//! let (keys, keyboard) = hid::keyboard();
//! let device = Device::new(0x1209, 0x0001, ["Maker", "Ghost keyboard", "1"]).function(keys);
//! let server = Server::bind("my mac", "127.0.0.1:7575")?.plug(device)?;
//! std::thread::spawn(|| server.run());
//! // once the computer has it
//! keyboard.type_text("Hello!");
//! # Ok(())
//! # }
//! ```
//!
//! [`class`] has the usual functions ready to use. To write your own, implement [`Function`].
//!
//! The library answers the standard requests every device must support. A function sees only its own class and vendor
//! requests, and the data on its endpoints.

pub mod class;
mod descriptors;
mod function;
mod outbox;
mod port;
mod server;
mod usbip;
mod virtualhere;

/// Keeps the example in there working.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

pub use descriptors::{Device, Direction, Layout, Speed, Transfer};
pub use function::{Control, Function, Host, Received, Setup};
pub use server::{Handle, Plug, Server};

/// Keeps a computer from making the server allocate without bound.
const MAX_TRANSFER: usize = 16 << 20;
