//! A text-only printer, whose paper is the terminal it was started from.

mod common;

use std::io::{self, Write};

use virtualusb::Device;
use virtualusb::class::printer::Printer;

/// Tells the computer which driver to look for.
const ID: &str = "MFG:virtualusb;MDL:Text Printer;CMD:TEXT;CLS:PRINTER;DES:virtualusb Text Printer;";

fn print(data: &[u8]) {
    let printable = |b: &u8| matches!(b, b'\n' | b'\t' | b' '..=b'~' | 0x80..);
    let mut text: Vec<u8> = data.iter().copied().filter(printable).collect();
    // a form feed ends the page
    if data.contains(&0x0c) {
        text.extend(b"\n- - - - - - - - - - - - - - - - - - - -\n");
    }
    let mut paper = io::stdout().lock();
    let _ = paper.write_all(&text).and_then(|()| paper.flush());
}

fn main() -> io::Result<()> {
    common::serve(Device::new(0x1209, 0x0001, ["virtualusb", "Text Printer", "PRINT1"]).function(Printer::new(ID, print)))
}
