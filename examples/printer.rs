//! A text-only printer, whose paper is the terminal it was started from.

use std::io::{self, Write};

use virtualusb::{Descriptors, Device, Host, Server, Setup, Stall};

const INTERFACES: &[u8] = &[
    9, 4, 0, 0, 2, 7, 1, 2, 0, // printer, bidirectional
    7, 5, 0x81, 2, 64, 0, 0, //
    7, 5, 0x02, 2, 64, 0, 0,
];

/// Tells the computer which driver to look for.
const ID: &str = "MFG:virtualusb;MDL:Text Printer;CMD:TEXT;CLS:PRINTER;DES:virtualusb Text Printer;";

struct Printer {
    descriptors: Descriptors,
}

impl Device for Printer {
    fn descriptors(&self) -> &Descriptors {
        &self.descriptors
    }

    fn attached(&mut self, _host: Host) {
        eprintln!("[printer connected]");
    }

    fn control(&mut self, setup: Setup, _data: &[u8]) -> Result<Vec<u8>, Stall> {
        match (setup.request_type, setup.request) {
            // device id, which starts with its own length
            (0xa1, 0) => Ok([&(ID.len() as u16 + 2).to_be_bytes(), ID.as_bytes()].concat()),
            // port status: selected, no error, paper loaded
            (0xa1, 1) => Ok(vec![0x18]),
            // soft reset
            (0x21 | 0x23, 2) => Ok(Vec::new()),
            _ => Err(Stall),
        }
    }

    fn received(&mut self, _endpoint: u8, data: &[u8]) {
        let printable = |b: &u8| matches!(b, b'\n' | b'\t' | b' '..=b'~' | 0x80..);
        let mut text: Vec<u8> = data.iter().copied().filter(printable).collect();
        // a form feed ends the page
        if data.contains(&0x0c) {
            text.extend(b"\n- - - - - - - - - - - - - - - - - - - -\n");
        }
        let mut paper = io::stdout().lock();
        let _ = paper.write_all(&text).and_then(|()| paper.flush());
    }
}

fn main() -> io::Result<()> {
    let descriptors = Descriptors::new(0x1209, 0x0001, ["virtualusb", "Text Printer", "PRINT1"], INTERFACES);
    Server::bind("virtualusb", "127.0.0.1:7575")?.plug(Printer { descriptors }).run()
}
