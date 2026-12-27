//! What devices can be made of, seen through USB/IP's list and VirtualHere's descriptors.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use virtualusb::class::audio::{Format, Microphone, Speaker};
use virtualusb::class::camera::{Camera, Mode, Picture, Scene};
use virtualusb::class::hid;
use virtualusb::class::printer::Printer;
use virtualusb::class::storage::Storage;
use virtualusb::{Control, Device, Direction, Function, Layout, Received, Server, Speed, Transfer};

/// A function made of a closure that describes it. It answers every request with its number.
struct Made<F>(u8, F);

impl<F: FnMut(&mut Layout) + Send + 'static> Function for Made<F> {
    fn describe(&mut self, usb: &mut Layout) {
        (self.1)(usb);
    }

    fn control(&mut self, request: Control) {
        request.reply([self.0]);
    }
}

fn device() -> Device {
    Device::new(0x1209, 0x0002, ["Maker", "Gadget", "1"])
}

fn plugs(device: Device) -> bool {
    Server::bind("", "127.0.0.1:0").unwrap().plug(device).is_ok()
}

fn describes(speed: Speed, describe: impl FnMut(&mut Layout) + Send + 'static) -> bool {
    plugs(device().speed(speed).function(Made(0, describe)))
}

/// Answers requests to a device that is in use, as raw as they come. None is a refusal.
struct Linux(TcpStream);

impl Linux {
    fn import(device: Device) -> Self {
        let server = Server::bind_usbip("127.0.0.1:0").unwrap().plug(device).unwrap();
        let mut stream = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        thread::spawn(|| server.run());
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut import = [0; 40];
        import[..4].copy_from_slice(&[1, 0x11, 0x80, 3]);
        import[8..12].copy_from_slice(b"1-11");
        stream.write_all(&import).unwrap();
        stream.read_exact(&mut [0; 320]).unwrap();
        Self(stream)
    }

    fn send(&mut self, setup: [u8; 8]) {
        let length = u16::from_le_bytes([setup[6], setup[7]]).into();
        let words = [1, 1, 0, u32::from(setup[0] >> 7), 0, 0, length, 0, u32::MAX, 0];
        self.0.write_all(&[&words.map(u32::to_be_bytes).concat()[..], &setup].concat()).unwrap();
    }

    fn ask(&mut self, setup: [u8; 8]) -> Option<Vec<u8>> {
        self.send(setup);
        let mut head = [0; 48];
        self.0.read_exact(&mut head).unwrap();
        let mut data = vec![0; u32::from_be_bytes(head[24..28].try_into().unwrap()) as usize];
        self.0.read_exact(&mut data).unwrap();
        (head[20..24] == [0; 4]).then_some(data)
    }

    fn configuration(&mut self) -> Vec<u8> {
        self.ask([0x80, 6, 0, 2, 0, 0, 255, 255]).unwrap()
    }
}

/// The descriptors of a type.
fn all(configuration: &[u8], kind: u8) -> Vec<&[u8]> {
    let (mut found, mut rest) = (Vec::new(), configuration);
    while let Some(length) = rest.first() {
        let (one, more) = rest.split_at((*length).into());
        if one[1] == kind {
            found.push(one);
        }
        rest = more;
    }
    found
}

/// Paints nothing, or breaks.
struct Black;

impl Scene for Black {
    fn draw(&mut self, _elapsed: Duration) -> Option<Picture> {
        None
    }
}

struct Broken;

impl Scene for Broken {
    fn draw(&mut self, _elapsed: Duration) -> Option<Picture> {
        // not the size that was asked for
        Some(Picture::new(Mode::new(2, 2, 1)))
    }
}

#[test]
fn every_class_fits_in_one_device() {
    let format = Format::new(48_000, 2);
    let mut linux = Linux::import(
        device()
            .speed(Speed::High)
            .function(hid::keyboard().0)
            .function(Printer::new("MFG:one;", |_| {}))
            .function(hid::mouse().0)
            .function(Camera::new(Mode::new(64, 48, 5), Black))
            .function(Printer::new("MFG:two;", |_| {}))
            .function(Speaker::new(format, |_| {}))
            .function(Microphone::new(format, |_| {}))
            .function(Storage::new("a", "b", vec![0; 512]).unwrap()),
    );
    let configuration = linux.configuration();
    assert_eq!(usize::from(u16::from_le_bytes([configuration[2], configuration[3]])), configuration.len());
    let mut endpoints: Vec<u8> = all(&configuration, 5).iter().map(|d| d[2]).collect();
    let count = endpoints.len();
    endpoints.sort_unstable();
    endpoints.dedup();
    assert_eq!((count, endpoints.len()), (11, 11));
    // one association for each function with two interfaces, and the right interfaces in it
    let associations: Vec<_> = all(&configuration, 11).iter().map(|d| (d[2], d[3], d[4])).collect();
    assert_eq!(associations, [(3, 2, 0x0e), (6, 2, 1), (8, 2, 1)]);
    // each gets its own requests. The printer's has the interface in the high half
    assert_eq!(linux.ask([0xa1, 0, 0, 0, 0, 1, 255, 0]).unwrap(), b"\0\x0aMFG:one;");
    assert_eq!(linux.ask([0xa1, 0, 0, 0, 0, 5, 255, 0]).unwrap(), b"\0\x0aMFG:two;");
    assert_eq!(linux.ask([0xa1, 3, 0, 0, 2, 0, 1, 0]).unwrap(), [1]);
    assert_eq!(linux.ask([0xa1, 0xfe, 0, 0, 10, 0, 1, 0]).unwrap(), [0]);
    let keyboard = linux.ask([0x81, 6, 0, 0x22, 0, 0, 255, 0]).unwrap();
    let mouse = linux.ask([0x81, 6, 0, 0x22, 2, 0, 255, 0]).unwrap();
    assert_ne!(keyboard, mouse);
    let hid = all(&configuration, 0x21);
    assert_eq!((usize::from(hid[0][7]), usize::from(hid[1][7])), (keyboard.len(), mouse.len()));
}

#[test]
fn requests_find_their_function() {
    let describe = |usb: &mut Layout| {
        usb.interface(0xff, 0, 0);
        usb.bulk_in();
    };
    let mut two = Linux::import(device().function(Made(1, describe)).function(Made(2, describe)));
    assert_eq!(two.ask([0xc1, 9, 0, 0, 1, 0, 1, 0]).unwrap(), [2]);
    assert_eq!(two.ask([0xc2, 9, 0, 0, 0x81, 0, 1, 0]).unwrap(), [1]);
    assert_eq!(two.ask([0xc2, 9, 0, 0, 0x82, 0, 1, 0]).unwrap(), [2]);
    // to nobody in particular
    assert_eq!(two.ask([0xc0, 9, 0, 0, 0, 0, 1, 0]), None);
    let mut one = Linux::import(device().function(Made(1, describe)));
    assert_eq!(one.ask([0xc0, 9, 0, 0, 0, 0, 1, 0]).unwrap(), [1]);
}

#[test]
fn recorded_descriptors_are_used_as_they_are() {
    let whole = [18, 1, 0x10, 0x01, 0xff, 0, 0, 8, 0x34, 0x12, 0x78, 0x56, 1, 2, 0, 1, 0, 1];
    let configuration = [9, 2, 25, 0, 1, 7, 0, 0x80, 50, 9, 4, 0, 0, 1, 0xff, 0, 0, 0, 7, 5, 0x85, 2, 8, 0, 0];
    let made = || Made(3, |_: &mut Layout| panic!("not asked to describe itself"));
    let mut linux =
        Linux::import(Device::from_descriptors(&whole, &configuration, &["Only name"], made()).descriptor(0x03ee, 0, &[4, 3, b'M', 0]));
    assert_eq!(linux.ask([0x80, 6, 0, 1, 0, 0, 18, 0]).unwrap(), whole);
    assert_eq!(linux.configuration(), configuration);
    assert_eq!(linux.ask([0x80, 6, 1, 3, 9, 4, 6, 0]).unwrap(), [20, 3, b'O', 0, b'n', 0]);
    assert_eq!(linux.ask([0x80, 6, 0xee, 3, 0, 0, 255, 0]).unwrap(), [4, 3, b'M', 0]);
    // the configuration's number is 7
    assert!(linux.ask([0x00, 9, 7, 0, 0, 0, 0, 0]).is_some());
    assert!(linux.ask([0x00, 9, 1, 0, 0, 0, 0, 0]).is_none());
    assert_eq!(linux.ask([0xc0, 1, 0, 0, 0, 0, 1, 0]).unwrap(), [3]);

    let refused = |device: &[u8], configuration: &[u8]| !plugs(Device::from_descriptors(device, configuration, &[], made()));
    assert!(refused(&whole[..17], &configuration));
    assert!(!plugs(Device::from_descriptors(&whole, &configuration, &[], made()).function(made())));
    assert!(refused(&whole, &[]));
    assert!(refused(&whole, &configuration[..24]));
    let mut bad = configuration;
    bad[18] = 0;
    assert!(refused(&whole, &bad));
}

#[test]
fn what_does_not_fit_is_refused() {
    assert!(!plugs(device()));
    assert!(!describes(Speed::Full, |_| {}));
    let endpoints = |count: usize| {
        move |usb: &mut Layout| {
            usb.interface(0xff, 0, 0);
            (0..count).for_each(|_| _ = (usb.bulk_in(), usb.bulk_out()));
        }
    };
    assert!(describes(Speed::Full, endpoints(15)));
    assert!(!describes(Speed::Full, endpoints(16)));
    assert!(!describes(Speed::Low, endpoints(1)));
    assert!(!describes(Speed::Full, |usb| _ = usb.bulk_in()));
    assert!(!describes(Speed::Full, |usb| {
        usb.interface(0xff, 0, 0);
        usb.interrupt_in(65, Duration::from_millis(1));
    }));
    assert!(!describes(Speed::Full, |usb| {
        usb.interface(0xff, 0, 0);
        usb.descriptor(&[0; 255]);
    }));
    let interfaces = |count: usize| move |usb: &mut Layout| (0..count).for_each(|_| _ = usb.interface(0xff, 0, 0));
    assert!(describes(Speed::Full, interfaces(255)));
    assert!(!describes(Speed::Full, interfaces(256)));
    // longer than a configuration can say it is
    assert!(!describes(Speed::Full, |usb| {
        usb.interface(0xff, 0, 0);
        (0..300).for_each(|_| usb.descriptor(&[0x24; 254]));
    }));
    let half = |format| device().function(Speaker::new(format, |_| {}));
    assert!(plugs(half(Format::new(96_000, 2))));
    assert!(!plugs(half(Format::new(768_000, 2))));
}

#[test]
fn intervals_depend_on_the_speed() {
    let describe = |usb: &mut Layout| {
        usb.interface(0xff, 0, 0);
        usb.interrupt_in(8, Duration::from_millis(1));
        usb.interrupt_in(8, Duration::from_millis(10));
        assert_eq!(usb.next_endpoint(Direction::In), 0x83);
        usb.isochronous_in(8);
        usb.endpoint(Direction::In, Transfer::Interrupt as u8, 8, 16, &[]);
    };
    let intervals = |speed| {
        let configuration = Linux::import(device().speed(speed).function(Made(0, describe))).configuration();
        all(&configuration, 5).iter().map(|d| d[6]).collect::<Vec<_>>()
    };
    assert_eq!(intervals(Speed::Full), [1, 10, 1, 16]);
    // 8 ms, the last power of two before 10
    assert_eq!(intervals(Speed::High), [4, 7, 4, 16]);
}

#[test]
fn a_class_that_breaks_in_its_own_thread_is_unplugged() {
    let camera = Camera::new(Mode::new(64, 48, 100), Broken);
    let microphone = Microphone::new(Format::new(48_000, 1), |_| panic!("a broken microphone, as part of the test"));
    // commit to a mode, and choose the setting with sound
    let start = [[0x21, 1, 0, 2, 1, 0, 0, 0], [0x01, 11, 1, 0, 1, 0, 0, 0]];
    for (device, start) in [device().speed(Speed::High).function(camera), device().function(microphone)].into_iter().zip(start) {
        let mut linux = Linux::import(device);
        linux.send(start);
        // there may be an answer first, or it may break too soon
        let end = std::iter::repeat_with(|| linux.0.read(&mut [0; 48])).find(|read| !matches!(read, Ok(1..)));
        assert!(!matches!(end, Some(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock));
    }
}

#[test]
fn nonsense_modes_and_formats_are_refused() {
    for mode in [Mode::new(0, 2, 1), Mode::new(3, 2, 1), Mode::new(2, 0, 1), Mode::new(2, 2, 0), Mode::new(65534, 65534, 30)] {
        assert!(!plugs(device().function(Camera::new(mode, Black))));
    }
    for format in [Format::new(0, 1), Format::new(48_000, 0), Format::new(48_000, 3), Format::new(1 << 24, 1)] {
        assert!(!plugs(device().function(Speaker::new(format, |_| {}))));
        assert!(!plugs(device().function(Microphone::new(format, |_| {}))));
    }
}

#[test]
fn settings_can_share_an_endpoint_and_have_names() {
    let mut linux = Linux::import(device().descriptor(0x0f00, 0, &[5, 15, 5, 0, 0]).function(Made(1, |usb: &mut Layout| {
        usb.interface(0xff, 0, 0);
        usb.name("Still");
        usb.alternate();
        usb.name("Moving");
        let endpoint = usb.isochronous_in(100);
        usb.alternate();
        usb.same_endpoint(endpoint, 1, 200, 1, &[]);
        assert_eq!(usb.bulk_in(), 0x82);
    })));
    let configuration = linux.configuration();
    let endpoints: Vec<_> = all(&configuration, 5).iter().map(|d| (d[2], d[4])).collect();
    assert_eq!(endpoints, [(0x81, 100), (0x81, 200), (0x82, 64)]);
    let interfaces: Vec<_> = all(&configuration, 4).iter().map(|d| (d[3], d[4], d[8])).collect();
    assert_eq!(interfaces, [(0, 0, 4), (1, 1, 5), (2, 2, 5)]);
    assert_eq!(linux.ask([0x80, 6, 5, 3, 9, 4, 4, 0]).unwrap(), [14, 3, b'M', 0]);
    // an object store takes USB 2.1
    assert_eq!(linux.ask([0x80, 6, 0, 1, 0, 0, 4, 0]).unwrap(), [18, 1, 1, 2]);
    assert_eq!(linux.ask([0x80, 6, 0, 0x0f, 0, 0, 255, 0]).unwrap(), [5, 15, 5, 0, 0]);

    // not its own, and twice in one setting
    assert!(!describes(Speed::Full, |usb| {
        usb.interface(0xff, 0, 0);
        let endpoint = usb.bulk_in();
        usb.interface(0xff, 0, 0);
        usb.same_endpoint(endpoint, 2, 64, 0, &[]);
    }));
    assert!(!describes(Speed::Full, |usb| {
        usb.interface(0xff, 0, 0);
        let endpoint = usb.bulk_in();
        usb.same_endpoint(endpoint, 2, 64, 0, &[]);
    }));
}

#[test]
fn a_disk_takes_one_command_at_a_time() {
    let mut linux = Linux::import(device().function(Storage::new("a", "b", vec![7; 1 << 20]).unwrap()));
    let send = |linux: &mut Linux, number: u32| {
        // read one sector
        let mut command = [&b"USBC"[..], &[0; 4], &512u32.to_le_bytes(), &[0x80, 0, 10, 0x28, 0, 0, 0, 0, 0, 0, 0, 1]].concat();
        command.resize(31, 0);
        let words = [1, number, 0, 0, 1, 0, 31, 0, u32::MAX, 0].map(u32::to_be_bytes).concat();
        linux.0.write_all(&[&words[..], &[0; 8], &command].concat()).unwrap();
        let mut head = [0; 48];
        linux.0.read_exact(&mut head).unwrap();
        i32::from_be_bytes(head[20..24].try_into().unwrap())
    };
    assert_eq!(send(&mut linux, 1), 0);
    // the answers have not been read
    assert_eq!(send(&mut linux, 2), -32);
    // starting over drops them
    assert!(linux.ask([0x21, 0xff, 0, 0, 0, 0, 0, 0]).is_some());
    assert_eq!(send(&mut linux, 3), 0);
}

#[test]
fn a_stopped_server_waits_for_its_devices() {
    struct Slow(mpsc::Sender<()>);

    impl Function for Slow {
        fn describe(&mut self, usb: &mut Layout) {
            usb.interface(0xff, 0, 0);
        }
    }

    impl Drop for Slow {
        fn drop(&mut self) {
            thread::sleep(Duration::from_millis(200));
            self.0.send(()).unwrap();
        }
    }

    let (done, finished) = mpsc::channel();
    let server = Server::bind_usbip("127.0.0.1:0").unwrap().plug(device().function(Slow(done.clone()))).unwrap();
    let handle = server.handle();
    // also for one that is out already
    handle.plug(device().function(Slow(done))).unwrap().unplug();
    let running = thread::spawn(|| server.run());
    handle.stop();
    running.join().unwrap().unwrap();
    assert_eq!(finished.try_iter().count(), 2);
}

#[test]
fn a_stopped_server_waits_for_the_threads_of_its_devices() {
    struct Slow(mpsc::Sender<()>);

    impl Drop for Slow {
        fn drop(&mut self) {
            thread::sleep(Duration::from_millis(200));
            self.0.send(()).unwrap();
        }
    }

    impl Scene for Slow {
        fn draw(&mut self, _elapsed: Duration) -> Option<Picture> {
            None
        }
    }

    let (done, finished) = mpsc::channel();
    let recording = Slow(done.clone());
    let microphone = Microphone::new(Format::new(48_000, 1), move |_| _ = &recording);
    let device = device().speed(Speed::High).function(Camera::new(Mode::new(64, 48, 30), Slow(done))).function(microphone);
    let server = Server::bind_usbip("127.0.0.1:0").unwrap().plug(device).unwrap();
    server.handle().stop();
    server.run().unwrap();
    assert_eq!(finished.try_iter().count(), 2);
}

/// Gets eight packets a millisecond, and hangs in the first until it is told to go on. Counts them.
struct Stuck(mpsc::Receiver<()>, mpsc::Sender<()>);

impl Function for Stuck {
    fn describe(&mut self, usb: &mut Layout) {
        usb.interface(0xff, 0, 0);
        usb.alternate();
        assert_eq!(usb.endpoint(Direction::Out, Transfer::Isochronous as u8, 8, 1, &[]), 1);
    }

    fn received(&mut self, _transfer: Received) {
        self.1.send(()).unwrap();
        // fails, and goes on, once the sender is gone
        let _ = self.0.recv();
    }
}

#[test]
fn a_function_that_hangs_loses_packets_and_nothing_else() {
    let (go_on, wait) = mpsc::channel();
    let (count, packets) = mpsc::channel();
    let other = Made(7, |usb: &mut Layout| {
        usb.interface(0xff, 0, 0);
        assert_eq!(usb.bulk_out(), 2);
    });
    let mut linux = Linux::import(device().speed(Speed::High).function(Stuck(wait, count)).function(other));
    assert!(linux.ask([0x01, 11, 1, 0, 0, 0, 0, 0]).is_some());

    // more than can wait of anything, from two transfers at a time
    let transfer = |number: u32| {
        let table: Vec<u32> = (0..500).flat_map(|n| [n, 1, 0, 0]).collect();
        let head = [1, number, 0, 0, 1, 0, 500, 0, 500, 1];
        [head.map(u32::to_be_bytes).concat(), vec![0; 8 + 500], table.iter().flat_map(|n| n.to_be_bytes()).collect()].concat()
    };
    let answer = |linux: &mut Linux| {
        let mut head = [0; 48];
        linux.0.read_exact(&mut head).unwrap();
        let [number, status, packets] = [4, 20, 32].map(|at| u32::from_be_bytes(head[at..at + 4].try_into().unwrap()));
        let table = if packets == u32::MAX { 0 } else { packets as usize * 16 };
        linux.0.read_exact(&mut vec![0; table]).unwrap();
        (number, status)
    };
    linux.0.write_all(&transfer(1)).unwrap();
    for number in 1..=10 {
        linux.0.write_all(&transfer(number + 1)).unwrap();
        assert_eq!(answer(&mut linux), (number, 0));
    }
    assert_eq!(answer(&mut linux), (11, 0));

    // the sound can be stopped, and the neighbour gets everything in the end
    assert!(linux.ask([0x01, 11, 0, 0, 0, 0, 0, 0]).is_some());
    linux.0.write_all(&[&[1, 20, 0, 0, 2, 0, 1, 0, u32::MAX, 0].map(u32::to_be_bytes).concat()[..], &[0; 8], &[1]].concat()).unwrap();
    linux
        .0
        .write_all(&[&[1, 21, 0, 1, 0, 0, 1, 0, u32::MAX, 0].map(u32::to_be_bytes).concat()[..], &[0xc1, 0, 0, 0, 1, 0, 1, 0]].concat())
        .unwrap();
    drop(go_on);
    assert_eq!(answer(&mut linux), (20, 0));
    assert_eq!(answer(&mut linux), (21, 0));
    // the one it hung in, and those that could wait
    assert_eq!(packets.try_iter().count(), 1025);
}
