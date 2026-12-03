# bootldr-host

Host-side tool for the ESP32 bootloader assignment. It talks to your bootloader
over the board's serial port. It can send a firmware image using the protocol in
[PROTOCOL.md](PROTOCOL.md), send raw bytes, and act as a serial monitor.

Works on Windows, Linux (Fedora, Ubuntu, Arch, ...) and macOS.

## Where your bootloader stores the image

Your bootloader receives a firmware image from this tool, checks it, and writes
it to flash. The image is a fake one: any file works, and it is never run.

| Rule | Value |
|---|---|
| Start address in flash | **`0x110000`** (the same on every ESP32 variant) |
| Maximum image size | **64 KB = 65,536 bytes = `0x10000`** |
| Region you may write | `0x110000` to `0x11FFFF`, nothing else |

- If START announces more than 65,536 bytes, reply NACK.
- Flash must be erased before it is written, and it erases in 4 KB (`0x1000`)
  sectors. Erase only the sectors the image needs.
- Never write outside the region. Everything below `0x110000` is in use: the
  Espressif 2nd-stage bootloader, the partition table, and your own bootloader
  (which starts at `0x10000`).
- When the host sends BOOT, just reply ACK. Nothing needs to be started. (Or
  pass `--no-boot` and BOOT is never sent.)

## Install

1. Install Rust with **rustup**: <https://rustup.rs>. Don't use your distro's
   `rustc` package, which may be too old (needs Rust 1.85+).
   - **Windows:** the rustup installer offers to install the Visual Studio C++
     Build Tools. Accept.
   - **Linux/macOS:** nothing else is needed (no `libudev` or other system
     libraries).
2. Build and install from this folder:

   ```sh
   cargo install --path .
   ```

   This puts `bootldr-host` (`bootldr-host.exe` on Windows) in `~/.cargo/bin`,
   which rustup already added to your `PATH`. To run it without installing:
   `cargo run --release -- <args>`.

### Serial port access

- **Linux:** your user must be allowed to open serial ports. Run the command
  below, then **log out and back in**:
  - Fedora / Ubuntu / Debian: `sudo usermod -aG dialout $USER`
  - Arch: `sudo usermod -aG uucp $USER`
- **Windows:** the ESP's built-in USB port works with no driver (Windows 10+).
  Boards with a CP210x or CH340/CH343 USB-UART chip may need that vendor's
  driver if no `COM` port appears in Device Manager.
- Only one program can have the port open at a time. Close `espflash monitor`,
  Arduino IDE, PuTTY, etc. first. (You still use `espflash` to flash the
  bootloader itself; just don't leave its monitor running.)

## Usage

```sh
bootldr-host ports                       # list USB serial ports
bootldr-host flash image.bin --reset     # reset board, then send image.bin to your bootloader
bootldr-host flash image.bin --reset -m  # ... then stay open and show what the board prints
bootldr-host ping                        # just check the bootloader answers HELLO
bootldr-host monitor --reset             # show device output; typed lines are sent to it
bootldr-host send --hex "a5 5a 01 00 00 25 b3 83 fe"   # send raw bytes, show the reply
bootldr-host send --text "hi" --newline
bootldr-host reset                       # reset the board and show its boot output
```

The port is found automatically if only one ESP/USB-serial device is plugged
in. Otherwise pass it: `-p COM5`, `-p /dev/ttyACM0`, `-p /dev/ttyUSB0`, or set
the `BOOTLDR_PORT` environment variable. Use `bootldr-host <command> --help` to
see every option.

Output from the board goes to stdout as-is. Messages from this tool go to
stderr and start with `[host]`:

```
[host] using /dev/ttyACM0 at 115200 baud
[host] waiting for bootloader (sending HELLO, up to 10s)...
my bootloader v0.1 waiting for update      <- printed by the board
[host] bootloader answered HELLO
[host] image: 5000 bytes, SHA-256 7ca5bd879f393d9dd05b14f38add9c0fc6b67928f7f2d261b2e47a32ee8219e3
[host] sent 1024/5000 bytes (20%)
...
[host] sent 5000/5000 bytes (100%)
[host] END acknowledged: device verified the image
[host] BOOT acknowledged
```

### Useful `flash` options

| Option | Default | Meaning |
|---|---|---|
| `--reset` | off | Reset the board first (via the RTS line, like esptool) |
| `--wait SECS` | 10 | How long to keep sending HELLO. Without `--reset`, you can start the tool and then press the board's RESET button. |
| `--chunk N` | 1024 | Data bytes per DATA frame (1-4092) |
| `--timeout SECS` | 5 | Wait for each ACK |
| `--start-timeout SECS` | 30 | Wait for the START ACK (erasing flash can be slow) |
| `--retries N` | 3 | Resends after a NACK/timeout |
| `--no-boot` | off | Don't send BOOT |
| `--wrong-hash` | off | Send a deliberately wrong SHA-256, to check your bootloader rejects it (see below) |
| `-m`, `--monitor` | off | Keep showing device output afterwards |
| `-v`, `--verbose` | off | Print every frame in hex and every reply |
| `-b`, `--baud` | 115200 | Only matters for USB-UART chip ports, not the built-in USB port |

The file is sent byte-for-byte. The host doesn't look at what's in it.

## Testing your bootloader

Make test images of awkward sizes: ones that aren't a multiple of 1024 or 4096
bytes are where bugs hide.

```sh
# Linux / macOS
head -c 5000 /dev/urandom > test.bin
```

```powershell
# Windows (PowerShell)
$b = New-Object byte[] 5000; (New-Object Random).NextBytes($b); [IO.File]::WriteAllBytes("$PWD\test.bin", $b)
```

Good sizes to try: 1, 5000, 65535, 65536 (should all succeed) and 65537
(should be rejected: START gets a NACK).

Also check that your bootloader rejects an image whose SHA-256 doesn't match:

```sh
bootldr-host flash test.bin --reset --wrong-hash
```

This passes (`END rejected as expected`) only if your bootloader NACKs END.
If it ACKs, the host reports that the hash isn't being checked.

After a successful `flash`, read the region back with `espflash` and compare it
with the file you sent. Close `bootldr-host` first, since only one program can
use the port.

```sh
# Linux / macOS
bootldr-host flash test.bin --reset
espflash read-flash 0x110000 $(stat -c%s test.bin) readback.bin   # macOS: stat -f%z test.bin
cmp test.bin readback.bin && echo PASS
```

```powershell
# Windows (PowerShell)
bootldr-host flash test.bin --reset
espflash read-flash 0x110000 (Get-Item test.bin).Length readback.bin
fc.exe /b test.bin readback.bin
```

`fc.exe` prints `no differences encountered` when they match. (Write `fc.exe`,
not `fc`: in PowerShell, `fc` means something else.)

## Debugging your bootloader

- Print debug text from the bootloader with `writeln!` on the same port. The
  host shows it between its own messages.
- `-v` shows exactly which frame was sent and whether you replied ACK, NACK or
  nothing.
- `send --hex` sends a single hand-made frame. PROTOCOL.md has example frames
  with correct CRCs to test with.
- "no ACK to HELLO": your bootloader isn't running, is reading a different port
  (USB-Serial-JTAG vs UART0), or isn't sending `0x06`. Try `monitor --reset` to
  see what the board prints after reset.

## Development

```sh
cargo test      # protocol encoding tests, including the PROTOCOL.md example frames
```

Code layout: `src/protocol.rs` (frame format), `src/link.rs` (serial port,
reset, ACK handling, log passthrough), `src/main.rs` (command-line interface).
