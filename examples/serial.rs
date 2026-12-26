//! A serial port that sends back whatever is typed into it, in upper case.
//!
//! Run it, add `localhost:7575` in the VirtualHere client, use the device, then open the new /dev/cu.usbmodem* port.

use virtualusb::{Descriptors, Device, Host, Server, Setup, Stall};

const DATA_IN: u8 = 0x82;

const INTERFACES: &[u8] = &[
    9, 4, 0, 0, 1, 2, 2, 1, 0, // control interface: cdc, abstract control model
    5, 0x24, 0x00, 0x10, 0x01, // cdc 1.10
    5, 0x24, 0x01, 0x00, 1, // call management
    4, 0x24, 0x02, 0x02, // supports line coding
    5, 0x24, 0x06, 0, 1, // interface 0 controls interface 1
    7, 5, 0x81, 3, 8, 0, 255, // notifications
    9, 4, 1, 0, 2, 10, 0, 0, 0, // data interface
    7, 5, 0x02, 2, 64, 0, 0, // from the computer
    7, 5, DATA_IN, 2, 64, 0, 0, // to the computer
];

struct Shout {
    descriptors: Descriptors,
    line_coding: Vec<u8>,
    host: Option<Host>,
}

impl Device for Shout {
    fn descriptors(&self) -> &Descriptors {
        &self.descriptors
    }

    fn attached(&mut self, host: Host) {
        self.host = Some(host);
    }

    fn control(&mut self, setup: Setup, data: &[u8]) -> Result<Vec<u8>, Stall> {
        match (setup.request_type, setup.request) {
            // set and get line coding, set control line state
            (0x21, 0x20) => self.line_coding = data.to_vec(),
            (0xa1, 0x21) => return Ok(self.line_coding.clone()),
            (0x21, 0x22) => {}
            _ => return Err(Stall),
        }
        Ok(Vec::new())
    }

    fn received(&mut self, _endpoint: u8, data: &[u8]) {
        if let Some(host) = &self.host {
            host.send(DATA_IN, &data.to_ascii_uppercase());
        }
    }
}

fn main() -> std::io::Result<()> {
    let mut descriptors = Descriptors::new(0x1209, 0x0001, ["virtualusb", "Shouting serial port", "SHOUT1"], INTERFACES);
    descriptors.device[4] = 2; // cdc
    // 115200 baud, 8n1
    let line_coding = vec![0x00, 0xc2, 0x01, 0x00, 0, 0, 8];
    let port = std::env::args().nth(1).and_then(|p| p.parse().ok()).unwrap_or(7575);
    Server::bind("virtualusb", ("127.0.0.1", port))?.plug(Shout { descriptors, line_coding, host: None }).run()
}
