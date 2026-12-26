# virtualusb

Write a USB device in Rust, and plug it into your Mac without any hardware.

```rust
impl Device for Shout {
    fn descriptors(&self) -> &Descriptors { &self.descriptors }

    fn attached(&mut self, host: Host) { self.host = Some(host); }

    fn received(&mut self, _endpoint: u8, data: &[u8]) {
        if let Some(host) = &self.host {
            host.send(0x82, &data.to_ascii_uppercase());
        }
    }
}

Server::bind("my mac", "127.0.0.1:7575")?.plug(Shout { … }).run()
```

macOS sees a real USB device and loads its own drivers for it. Your program is an ordinary process: no kernel extension,
no entitlement, no Apple developer account, nothing to sign.

## How it works

Creating USB devices on macOS takes an entitlement that Apple hands out selectively. The makers of
[VirtualHere](https://www.virtualhere.com), which shares USB devices over a network, have it for their client.
Normally that client talks to their server, which runs on another machine, often a small Linux box, and passes on what is plugged in there.

virtualusb is an open source server that speaks the same protocol, but there is nothing plugged in: the devices are your code.
Run it on the same Mac as the client, and the network is just localhost.

```
your Device  ←→  virtualusb  ←→  localhost:7575  ←→  VirtualHere client  ←→  macOS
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
| `printer` | a text-only printer that prints to the terminal |
| `webcam` | a camera filming a test card, for any program that uses cameras |

Use `--release` for the camera. To make your own, implement `Scene` from `examples/webcam/camera.rs`, which draws one picture at a time.

`"$VH" -t "AUTO USE HUB,virtualusb"` plugs in everything from the server whenever it runs. The same command turns that off again.

## Write your own

```bash
cargo add --git https://github.com/PacAnimal/virtualusb
```

Implement `Device`. Only `descriptors` is required:

| | |
|---|---|
| `descriptors` | what the device is. `Descriptors::new` takes the ids, the names, and your interfaces and endpoints as bytes |
| `attached` | plugged in, or reset. Keep the `Host` to send data, from any thread |
| `received` | data arrived on an OUT endpoint |
| `control` | a class or vendor request on endpoint 0. Return the reply, or `Err(Stall)` to refuse |
| `detached` | unplugged |

`host.send(endpoint, data)` queues one transfer on an IN endpoint until the computer reads it, and `host.stall(endpoint)` a refusal.
`host.queued(endpoint)` tells how many are waiting, and `host.clear(endpoint)` drops them.
The library answers all standard requests from the descriptors, and takes care of resets, aborted transfers and several clients.

Calls come one at a time, so do not block in them. `examples/serial.rs` is a complete device in under 80 lines.
A server takes any number of devices: call `plug` once for each.

A device needs a vendor and product id. `1209:0001` from [pid.codes](https://pid.codes) is free for private tests. Get your own before handing a device out.

## Limits

- Control, interrupt and bulk transfers work. Isochronous transfers, which audio devices need, and USB 3 are not supported.
  Cameras can do without: the example streams 1280×720 at 30 frames per second over a bulk endpoint.
- Devices cannot be added or removed while the server runs.
- The client accepts servers without a VirtualHere licence on port 7575 only, so run one server at a time, with all your devices. virtualusb says it has none.
- The protocol has no authentication. Stay on localhost unless anyone who can reach the port may use your devices.
  Even there, any program on the computer can.
- When it connects to a server, the client sends your full name, login and computer name, unencrypted. virtualusb passes them on to other connected clients
  while a device is in use, as the original does, and stores nothing.
- Made and tested with client 6.0.3 on macOS. The client also exists for Windows and Linux, which are untested. A new version may change the protocol.

virtualusb is an independent implementation, for interoperability, and contains no VirtualHere code.
It is not affiliated with or endorsed by VirtualHere. If you want to share real USB devices, buy theirs.

## Licence

MIT or Apache-2.0, at your choice.
