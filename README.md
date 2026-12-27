# virtualusb

Write a USB device in Rust, and plug it into your computer without any hardware.

```rust,no_run
use virtualusb::class::serial::{Line, Port, Serial};
use virtualusb::{Device, Server};

struct Shout(Option<Line>);

impl Port for Shout {
    fn attached(&mut self, line: Line) {
        self.0 = Some(line);
    }

    fn received(&mut self, data: &[u8]) {
        if let Some(line) = &self.0 {
            line.write(&data.to_ascii_uppercase());
        }
    }
}

fn main() -> std::io::Result<()> {
    let device = Device::new(0x1209, 0x0001, ["Maker", "Shouting serial port", "1"]).function(Serial::new(Shout(None)));
    Server::bind("my mac", "127.0.0.1:7575")?.plug(device)?.run()
}
```

The computer sees a real USB device and loads its own drivers for it. Your program is an ordinary process: no kernel extension,
no entitlement, no Apple developer account, nothing to sign.

It works on a Mac through the VirtualHere client, and on Linux with nothing but the kernel. [More on Linux](#linux).

## How it works

Creating USB devices on macOS takes an entitlement that Apple hands out selectively. The makers of
[VirtualHere](https://www.virtualhere.com), which shares USB devices over a network, have it for their client.
Normally that client talks to their server, which runs on another machine, often a small Linux box, and passes on what is plugged in there.

virtualusb is an open source server that speaks the same protocol, but there is nothing plugged in: the devices are your code.
Run it on the same Mac as the client, and the network is just localhost.

```text
your code  ←→  virtualusb  ←→  localhost:7575  ←→  VirtualHere client  ←→  macOS
```

What goes over the wire is in [PROTOCOL.md](PROTOCOL.md).

## Install the VirtualHere client

It is closed source, and made by VirtualHere, not by this project. Get it from their site or from Homebrew:

- Download the macOS client from <https://www.virtualhere.com/usb_client_software>, open the disk image and drag the app to Applications, **or**
- `brew install --cask virtualhere`

Start it, and add this computer as a server, once: right-click *USB Servers*, choose *Specify USB Server...*, and add `127.0.0.1:7575`.

Or from a terminal, with the client running:

```bash
VH=/Applications/VirtualHereUniversal.app/Contents/MacOS/VirtualHereUniversal
"$VH" -t "MANUAL HUB ADD,127.0.0.1:7575"
```

## Try it

You need [Rust](https://rustup.rs). A serial port that sends back what it gets, in upper case:

```bash
git clone https://github.com/PacAnimal/virtualusb
cd virtualusb
cargo run --example serial
```

*Shouting serial port* appears in the client within half a minute. Right-click it and choose *Use this device*, or:

```bash
"$VH" -t LIST                     # shows the device's address
"$VH" -t "USE,virtualusb.11"
```

Then talk to it: `screen /dev/cu.usbmodemSHOUT11` (leave with ctrl-a, k).
"STOP USING,virtualusb.11" unplugs it, and so does ending the program.

There is more to plug in, one example at a time, as they all listen on the same port:

| | |
|---|---|
| `serial` | a serial port that shouts back |
| `usb_stick [file]` | a 16 MB disk, in memory or in a file. macOS may ask before it mounts |
| `keyboard [text]` | a keyboard that types a line every ten seconds, wherever the cursor is |
| `printer` | a text-only printer that prints to the terminal |
| `audio` | a microphone that hears a tuning fork, and a speaker with a level meter |
| `webcam` | a camera filming a test card, for any program that uses cameras |
| `everything` | a serial port, keyboard, mouse, disk, printer, speaker and microphone in one device |
| `hotplug` | serial ports that come and go |
| `custom` | a relay board of its own kind, for programs that use libusb |

Use `--release` for the camera.

`"$VH" -t "AUTO USE HUB,virtualusb"` plugs in everything from the server whenever it runs. The same command turns that off again.

## Linux

Linux has a client built in, for USB/IP. Use `Server::bind_usbip("127.0.0.1:3240")` instead of `Server::bind`, or start an example with
`--usbip`:

```bash
cargo run --example serial -- --usbip
sudo modprobe vhci-hcd
sudo usbip attach -r 127.0.0.1 -b 1-11
```

The `usbip` command is in a package of that name, or in `linux-tools`. `usbip port` shows what is attached, and `sudo usbip detach -p 00` lets go of it.

## Write your own

```bash
cargo add --git https://github.com/PacAnimal/virtualusb
```

A `Device` has one or more functions. These are ready to use, in `virtualusb::class`:

| | Your part |
|---|---|
| `serial::Serial` | a `Port`, which gets what is written and writes back |
| `hid::keyboard()`, `hid::mouse()` | nothing. Each comes with a handle that presses the buttons |
| `hid::Hid` | a report descriptor and a `Handler`, for gamepads and the like |
| `storage::Storage` | a `Disk`. A `Vec<u8>` or a `File` will do |
| `printer::Printer` | a closure that gets the pages |
| `audio::Speaker`, `audio::Microphone` | a closure that plays or records samples |
| `camera::Camera` | a `Scene`, which draws one picture at a time |

Add as many as there is room for, up to 15 endpoints each way. The numbers, addresses and descriptors that hold them together are worked out for you.

For anything else, implement `Function`. All its methods are optional but the first, in practice:

| | |
|---|---|
| `describe` | lists the interfaces and endpoints, and keeps the addresses it is given |
| `attached` | plugged in, or reset. Keep the `Host` to send data, from any thread |
| `configured`, `alternate` | the computer chose a configuration, or a setting of an interface |
| `control` | a class or vendor request on endpoint 0. Reply, accept, or stall to refuse |
| `received` | data arrived on an OUT endpoint |
| `halt_cleared` | the computer starts an endpoint afresh. Some drivers stop a stream this way |
| `detached` | unplugged |
| `claims` | whether to get a request that names none of the function's interfaces and endpoints |

`host.send(endpoint, data)` queues one transfer on an IN endpoint until the computer reads it, and `host.stall(endpoint)` a refusal.
`host.queued(endpoint)` tells how many are waiting, and `host.clear(endpoint)` drops them.
The library answers all standard requests, and takes care of resets, aborted transfers, timing and several clients.

Every device has a thread of its own, and gets its calls one at a time. Requests and data can be kept and answered later, from any thread,
and the computer waits for just that one, and for more to the same endpoint. A device that panics is unplugged, and the others go on.
A function with threads of its own can do the same with `host.unplug()`.
`examples/custom.rs` is a complete function in under 100 lines.

`Device::from_descriptors` takes descriptors as they are, to stand in for a device you have recorded.

`server.handle()` plugs devices in and out while the server runs, and stops it.

A device needs a vendor and product id. `1209:0001` from [pid.codes](https://pid.codes) is free for private tests. Get your own before handing a device out.

## Limits

- USB 3 is not supported, and neither are control endpoints other than 0.
- `host.stall` and `Received::stall` fail one transfer. The endpoint does not stay halted.
- VirtualHere's client accepts servers without a VirtualHere licence on port 7575 only, so run one server at a time, with all your devices. virtualusb says it has none.
- A computer that disappears from the network without a word keeps its USB/IP device until it is unplugged here. VirtualHere's client is missed after 20 seconds.
- A server takes 64 connections at a time, and hangs up on more. Over USB/IP, every device in use has one of its own.
- Isochronous data does not wait. A function that falls 1024 packets behind, a second of sound, loses some.
- Neither protocol has authentication. Stay on localhost unless anyone who can reach the port may use your devices.
  Even there, any program on the computer can.
- When it connects to a server, VirtualHere's client sends your full name, login and computer name, unencrypted. virtualusb passes them on to other connected clients
  while a device is in use, as the original does, and stores nothing.
- Everything in `virtualusb::class` has been tested with the drivers of Linux 6.12, over USB/IP and with VirtualHere's client 6.0.3.
- On a Mac, the serial port, keyboard, mouse, disk and printer work with the drivers of macOS, and it finds the camera, which made pictures there
  in an earlier version of this library. **Speakers and microphones do not work on a Mac**: macOS finds them, but gives up before the first sound,
  as VirtualHere's client does not support USB audio there.
- Nothing has been tried on Windows. A new version of the client may change the protocol.

virtualusb is an independent implementation, for interoperability, and contains no VirtualHere code.
It is not affiliated with or endorsed by VirtualHere. If you want to share real USB devices, buy theirs.

## Licence

MIT or Apache-2.0, at your choice.
