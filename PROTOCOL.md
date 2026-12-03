# Bootloader UART protocol

This is the protocol `bootldr-host` speaks. Your bootloader must implement the
device side.

## Link

The host talks to the ESP32 over one serial port. Your bootloader must read and
write on the same one:

| Board port | On the ESP32 | esp-hal driver | Baud |
|---|---|---|---|
| Built-in USB ("USB" connector, shows up as `/dev/ttyACM*` / `COMx`, USB ID `303a:1001`) | USB-Serial-JTAG | `esp_hal::usb::usb_serial_jtag::UsbSerialJtag` | ignored |
| USB-UART chip ("UART" connector, `/dev/ttyUSB*` / `COMx`) | UART0 | `esp_hal::uart::Uart` | 115200 8N1 (change with `--baud`) |

Integers are **little-endian**.

## Frames (host → device)

```
 offset  size  field
 0       1     magic0 = 0xA5
 1       1     magic1 = 0x5A
 2       1     cmd
 3       2     len      (u16, number of payload bytes, 0..=4096)
 5       len   payload
 5+len   4     crc      (u32, CRC-32 of bytes 2 .. 5+len, i.e. cmd + len + payload)
```

**CRC-32** is the common zlib/Ethernet one (also called CRC-32/ISO-HDLC):
reflected polynomial `0xEDB88320` (normal form `0x04C11DB7`), initial value
`0xFFFFFFFF`, final XOR `0xFFFFFFFF`. Check value: `"123456789"` → `0xCBF43926`.
In Rust (`no_std`): `crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC)` from the
[`crc`](https://crates.io/crates/crc) crate.

This CRC only protects one frame in transit. The image as a whole is checked
separately, with the SHA-256 hash sent in START (see below).

The magic bytes are not covered by the CRC. They let you find the start of a
frame: if you see bytes that aren't `A5 5A`, skip them until you do.
Your bootloader **must** be able to resynchronise like this. Garbage on the line
is normal (e.g. after a reset, or when Linux's ModemManager probes a new
`ttyACM` port).

## Replies (device → host)

After every complete frame, the device sends **one byte**:

| Byte | Meaning |
|---|---|
| `0x06` (ACK) | Frame was valid and the command succeeded |
| `0x15` (NACK) | Bad CRC, bad length, unknown command, or the command failed |

Every other byte from the device is printed on the host's terminal. That means
you can print debug text (`writeln!`) on the same port. Plain text never
contains `0x06` or `0x15`, so it won't be mistaken for a reply. Don't send other
raw binary data.

## Commands

| cmd | Name | Payload | Device should |
|---|---|---|---|
| `0x01` | HELLO | none | ACK. The host sends this repeatedly until it gets an ACK, so you may see several. |
| `0x02` | START | `size: u32`, then `sha256: [u8; 32]` (36 bytes) | Get ready to receive an image of `size` bytes whose SHA-256 hash is `sha256` (e.g. erase the sectors it will use). NACK if `size` is 0 or more than 65,536; otherwise ACK when ready. |
| `0x03` | DATA | `offset: u32`, then `len - 4` bytes of data | Store the bytes at flash address `0x110000 + offset`. ACK when done. |
| `0x04` | END | none | Check that exactly `size` bytes were received and their SHA-256 equals `sha256` from START. ACK if so, otherwise NACK. |
| `0x05` | BOOT | none | Send ACK. Nothing needs to be started (the image is a fake one). |

### The SHA-256 check

The 32 hash bytes are sent in their normal order: the same order as the hex
string printed by `sha256sum` (Linux), `Get-FileHash` (Windows) or
`bootldr-host flash`. Unlike the integers, they are **not** little-endian.

You don't need to keep the whole image in RAM to check it. Feed each DATA
chunk into the hash as it arrives, and compare the result at END. In Rust
(`no_std`), the [`sha2`](https://crates.io/crates/sha2) crate does this:

```rust
use sha2::{Digest, Sha256};
let mut hasher = Sha256::new();   // at START
hasher.update(chunk);             // for each new DATA chunk
let hash: [u8; 32] = hasher.finalize().into();   // at END
```

esp-hal also has a driver for the chip's built-in SHA hardware
(`esp_hal::sha`), if you want to try it.

To test that your bootloader really rejects a bad image, run
`bootldr-host flash image.bin --wrong-hash`. The host sends a deliberately
wrong hash, and reports success only if your bootloader NACKs END.

### Where the image goes

| Rule | Value |
|---|---|
| Start address in flash | **`0x110000`** (the same on every ESP32 variant) |
| Maximum image size | **64 KB = 65,536 bytes = `0x10000`** |
| Region you may write | `0x110000` to `0x11FFFF`, nothing else |

Flash erases in 4 KB (`0x1000`) sectors and must be erased before it is written.
Erase only the sectors the image needs. Everything below `0x110000` is in use
(Espressif's 2nd-stage bootloader, the partition table, and your own bootloader
starting at `0x10000`), so never write outside the region.

## A full update

```
host                                   device
 | HELLO                     ------->  |
 |                          <-------   | ACK
 | START size, sha256        ------->  |  (check size, erase sectors)
 |                          <-------   | ACK
 | DATA offset=0,    bytes   ------->  |  (write at 0x110000 + offset)
 |                          <-------   | ACK
 | DATA offset=1024, bytes   ------->  |
 |                          <-------   | ACK
 |  ...                                |
 | END                       ------->  |  (check size + SHA-256)
 |                          <-------   | ACK
 | BOOT                      ------->  |
 |                          <-------   | ACK
```

## Rules the host follows (so you can rely on them)

- Only one frame is in flight at a time. The host waits for the reply before
  sending the next frame, so you never need to buffer more than one frame (4105
  bytes max).
- DATA frames arrive in order. Each one starts where the previous one ended
  (`offset` = 0, n, 2n, ...). The last one may be shorter. **The chunk size is
  not fixed** (default 1024, `--chunk` can set anything up to 4092), so use
  `len - 4`.
- If the host gets a NACK or no reply in time (default 5 s; 30 s for START),
  it **resends the same frame**, up to 3 times. So you can receive the same
  DATA frame twice, e.g. if your ACK was lost. Handle this: a DATA frame that
  repeats the previous chunk should just be ACKed again, not stored twice, and
  not added to the hash twice. Likewise, if END is resent, reply with the same
  answer as before.
- The image is sent byte-for-byte from the file given to `bootldr-host flash`.
  The host doesn't look at or change its contents.

## Example frames

Sending the 5-byte image `hello`, whose SHA-256 is
`2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824`:

```
HELLO  a5 5a 01 00 00 25 b3 83 fe
START  a5 5a 02 24 00 05 00 00 00
       2c f2 4d ba 5f b0 a3 0e 26 e8 3b 2a c5 b9 e2 9e
       1b 16 1e 5c 1f a7 42 5e 73 04 33 62 93 8b 98 24
       40 2b 1e 46
DATA   a5 5a 03 09 00 00 00 00 00 68 65 6c 6c 6f 81 7b 34 87
END    a5 5a 04 00 00 ce 71 48 f8
BOOT   a5 5a 05 00 00 f9 1b 8a f9
```

(START is one 45-byte frame, split over four lines here: header and size,
the 32 hash bytes, then the frame CRC.)

Use these as unit-test vectors for your parser. You can also send them by
hand:

```sh
bootldr-host send --hex "a5 5a 01 00 00 25 b3 83 fe"
```

If your bootloader works, the host prints `\x06` (your ACK). It prints `\x15`
if you NACKed it.
