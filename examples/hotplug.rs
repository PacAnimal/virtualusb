//! Serial ports that come and go: one more each time you press enter, up to three, and then they leave again.

mod common;

use std::{io, thread};

use virtualusb::Device;
use virtualusb::class::serial::{Line, Port, Serial};

struct Greeter;

impl Port for Greeter {
    fn attached(&mut self, line: Line) {
        line.write(b"Hello!\r\n");
    }

    fn received(&mut self, _data: &[u8]) {}
}

fn main() -> io::Result<()> {
    let server = common::server()?;
    let handle = server.handle();
    println!("Press enter to plug in or out, or ctrl-d to stop.");
    thread::spawn(move || {
        let mut plugs = Vec::new();
        let mut leaving = false;
        for (n, line) in io::stdin().lines().enumerate() {
            if line.is_err() {
                break;
            }
            leaving = if leaving { !plugs.is_empty() } else { plugs.len() == 3 };
            if leaving {
                let plug: virtualusb::Plug = plugs.remove(0);
                plug.unplug();
                println!("{} is out", plug.address());
                continue;
            }
            let names = ["virtualusb", "Passing serial port", &format!("PASSING{n}")];
            match handle.plug(Device::new(0x1209, 0x0001, names).function(Serial::new(Greeter))) {
                Ok(plug) => {
                    println!("{} is in", plug.address());
                    plugs.push(plug);
                }
                Err(e) => eprintln!("{e}"),
            }
        }
        handle.stop();
    });
    server.run()
}
