# VirtualHere's protocol

What the client (6.0.3, macOS and Linux) and server (4.8.9, Linux) say to each other. TCP port 7575, unencrypted and unauthenticated by default.
Numbers are little-endian. "Seen" means recorded from the originals; "read" means taken from the server's code and never seen in use.

## Framing

| Size | |
|---|---|
| u32 | compressed size, or 0 when the message is not compressed |
| u32 | real size |
| … | the message, as an LZ4 block when compressed |

Every message starts with 33 bytes:

| Offset | Size | |
|---|---|---|
| 0 | u8 | type |
| 1 | u32 | 0 |
| 5 | 20 bytes | the client's tag, copied into the reply. The client counts up in the u32 at 17 |
| 25 | u32 | device address, or 0 |
| 29 | u32 | payload size |

Offsets below are into the payload.

## Session

| Type | From | Payload |
|---|---|---|
| `00` hello | client | 132 bytes: user name (64), computer name (64), version `06 00 03 00` |
| `01` server info | server | 724 bytes, below |
| `18` notice | server | text for the user, such as the edition. Optional |
| `09` list | client | empty. Answered with one `10` per device |
| `10` device | server | 571 bytes, below. Also sent to every client when a device is plugged in, changes or is unplugged |
| `0a` / `0b` ping, pong | client / server | empty, about every 3 s |
| `0c` / `0f` keepalive, echo | server / client | u32 counter, about every 4 s |
| `19` use | client | empty. Answered with `27` |
| `27` result | server | 65878 bytes, below |
| `23` stop using | client | empty. Waiting transfers fail with -108, then `07` |
| `07` released | server | u32, 1. Also when the device was unplugged |

**Server info:** `08`, name at 1, serial number at 129, licensed devices (u16) at 166, 16-byte connection id at 168, version `04 08 09` at 184,
host name at 188, network interface at 444. The rest, from 700, is for their EasyFind relay and may be zero.
One licensed device means no licence. The client then refuses to use devices unless the port is 7575.

**Device:** vendor and product id at 0, manufacturer (64) at 4, product (64) at 68, address (u32) at 132, state at 136 (0 unplugged, 1 free, 3 in use),
connection id of the user at 137, their IPv4 address at 153, number of configurations at 221, number of interfaces at 222, class, subclass
and protocol of the first interface at 223, user name at 226, serial number (128) at 306, computer name at 434, `01 01` at 499,
time of connection as text at 539.

**Result:** i32 at 0, where 1 is success and anything negative is not (-3: trial expired). Speed at 4 (0 low, 1 full, 2 high). The device
descriptor at 5, followed by the configuration descriptor. Product at 65558, serial number at 65686, server serial number at 65814.

## Transfers

Errors are negative Linux errno values: -32 stall, -2 aborted, -108 device gone, -19 no such device.

| Type | Payload |
|---|---|
| `0d` control | 8 zero bytes, the setup packet (8), data to the device |
| `0e` reply | the setup packet (8), i32 status, u32 size, then for reads the data, padded to the size asked for |
| `12` transfer | u32 endpoint, u8 0, u32 transfer type (1 interrupt, 3 bulk), u32 size, data to the device |
| `13` reply | i32 size or error, then for reads the data, padded to the size asked for |
| `4a` transfer | as `12`, with a stream number in place of the type. Read |
| `4d` isochronous | u32 endpoint, u8 0, u32 size of all data, u32 0, u32 number of packets, the packets, data to the device |
| `4c` reply | for reads that worked: u32 size of the data, u32 start frame, u32 number of errors, the packets, then the data of each packet, only as much as there is |
| `25` reply | for writes, and reads that failed: i32 size or error, u32 start frame, u32 number of errors, the packets, then for reads zeros, as many as the size asked for |
| `24` isochronous | as `4d`, with at most 128 packets. Read. Answered with `25`, also when a read worked |

An isochronous packet is u32 size asked for, u32 actual size, i32 status. Those of a cancelled transfer have status -18.

`12` serves both interrupt and bulk endpoints. Reads wait until the device has something to say. A read ends when it is full or the device ends its transfer.

These answer with an i32 status:

| Type | Reply | |
|---|---|---|
| `16` | `17` | reset the device. Seen, right after `27` |
| `33` | `17` | reset, then set the configuration and interfaces. Read |
| `1a` | `1b` | clear halt, u32 endpoint. Read |
| `1c` | `1d` | reset endpoint, u32 endpoint. Read |
| `1e` | `1f` | abort all transfers, u32 endpoint. Read |
| `32` | `20` | abort and reset endpoint, u32 endpoint. Read |
| `14` | `15` | port status. The reply adds the u16 a hub would give: `0103`, plus `0400` for high speed or `0200` for low. Read |
