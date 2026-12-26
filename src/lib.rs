//! Implement [`Device`], hand it to a [`Server`], and the VirtualHere client plugs it in as if it were real hardware.
//!
//! The library answers the standard requests every device must support, from the [`Descriptors`]. The device sees
//! only its own class and vendor requests, and the data on its endpoints. Isochronous endpoints are not supported.

mod device;
mod protocol;
mod server;

pub use device::{Descriptors, Device, Host, Setup, Speed, Stall};
pub use server::Server;
