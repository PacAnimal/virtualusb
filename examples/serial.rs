//! A serial port that sends back whatever is typed into it, in upper case.

mod common;

use virtualusb::Device;
use virtualusb::class::serial::{Line, Port, Serial};

#[derive(Default)]
struct Shout {
    line: Option<Line>,
}

impl Port for Shout {
    fn attached(&mut self, line: Line) {
        self.line = Some(line);
    }

    fn received(&mut self, data: &[u8]) {
        if let Some(line) = &self.line {
            line.write(&data.to_ascii_uppercase());
        }
    }
}

fn main() -> std::io::Result<()> {
    common::serve(Device::new(0x1209, 0x0001, ["virtualusb", "Shouting serial port", "SHOUT1"]).function(Serial::new(Shout::default())))
}
