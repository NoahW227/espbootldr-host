//! Serial port handling: picking a port, opening it without resetting the
//! board, sending frames, and waiting for ACK/NACK while passing any other
//! bytes from the device through to the terminal as log output.

use std::io::{self, ErrorKind, Read, Write};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serialport::{SerialPort, SerialPortType};

use crate::protocol::{encode_frame, Cmd, ACK, NACK};

/// How long a single read() blocks. Short so we can poll deadlines.
const POLL: Duration = Duration::from_millis(20);

const VID_ESPRESSIF: u16 = 0x303A; // built-in USB-Serial-JTAG (C3/C6/S3/H2...)
const VID_SILABS: u16 = 0x10C4; // CP210x
const VID_WCH: u16 = 0x1A86; // CH340/CH343
const VID_FTDI: u16 = 0x0403; // FT232

/// Print a status line from the host on stderr, so it can be told apart from
/// device output (which goes to stdout).
#[macro_export]
macro_rules! host {
    ($($arg:tt)*) => {{
        $crate::link::end_device_line();
        eprintln!("[host] {}", format_args!($($arg)*));
    }};
}

// ---- device log output ----------------------------------------------------

static DEVICE_MID_LINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// If the device printed a partial line, finish it so host messages start on a
/// fresh line.
pub fn end_device_line() {
    use std::sync::atomic::Ordering;
    if DEVICE_MID_LINE.swap(false, Ordering::Relaxed) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

/// Turns raw device bytes into printable text. Valid UTF-8 is passed through,
/// other bytes are shown as `\xNN`. Handles UTF-8 sequences split across reads.
#[derive(Default)]
pub struct DevicePrinter {
    pending: Vec<u8>,
}

impl DevicePrinter {
    pub fn print(&mut self, bytes: &[u8]) {
        use std::sync::atomic::Ordering;
        if bytes.is_empty() {
            return;
        }
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    push_visible(&mut text, s);
                    rest = &[];
                    break;
                }
                Err(e) => {
                    let (good, bad) = rest.split_at(e.valid_up_to());
                    push_visible(&mut text, std::str::from_utf8(good).unwrap());
                    match e.error_len() {
                        Some(n) => {
                            for b in &bad[..n] {
                                text.push_str(&format!("\\x{b:02x}"));
                            }
                            rest = &bad[n..];
                        }
                        None => {
                            // Incomplete sequence at the end: wait for more bytes,
                            // unless it can't be the start of a real character.
                            if bad.len() >= 4 {
                                text.push_str(&format!("\\x{:02x}", bad[0]));
                                rest = &bad[1..];
                            } else {
                                rest = bad;
                                break;
                            }
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        if text.is_empty() {
            return;
        }
        DEVICE_MID_LINE.store(!text.ends_with('\n'), Ordering::Relaxed);
        let mut out = io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }
}

/// Keep newlines/tabs, escape other control characters so stray binary bytes
/// don't mess up the terminal.
fn push_visible(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            '\r' => {} // device usually sends \r\n; drop \r to avoid blank lines on some terminals
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
}

// ---- port selection ---------------------------------------------------------

pub fn list_ports(all: bool) -> Result<()> {
    let mut ports = serialport::available_ports().context("could not list serial ports")?;
    let total = ports.len();
    if !all {
        // Built-in motherboard ports (ttyS*, COM1) are never the ESP.
        ports.retain(|p| matches!(p.port_type, SerialPortType::UsbPort(_)));
    }
    ports.sort_by(|a, b| a.port_name.cmp(&b.port_name));
    if ports.is_empty() {
        println!("No USB serial ports found ({total} other ports hidden, see --all).");
        println!("Check the cable (some USB cables are charge-only) and drivers.");
        return Ok(());
    }
    for p in ports {
        match &p.port_type {
            SerialPortType::UsbPort(u) => {
                let what = match u.vid {
                    VID_ESPRESSIF => " (Espressif USB-Serial-JTAG)",
                    VID_SILABS => " (CP210x USB-UART)",
                    VID_WCH => " (CH34x USB-UART)",
                    VID_FTDI => " (FTDI USB-UART)",
                    _ => "",
                };
                println!(
                    "{:<20} USB {:04x}:{:04x}{} {}",
                    p.port_name,
                    u.vid,
                    u.pid,
                    what,
                    u.product.as_deref().unwrap_or("")
                );
            }
            SerialPortType::PciPort => println!("{:<20} PCI", p.port_name),
            SerialPortType::BluetoothPort => println!("{:<20} Bluetooth", p.port_name),
            SerialPortType::Unknown => println!("{:<20} unknown", p.port_name),
        }
    }
    Ok(())
}

/// Use the given port, or find the ESP automatically.
pub fn choose_port(requested: Option<&str>) -> Result<String> {
    if let Some(p) = requested {
        return Ok(p.to_string());
    }
    let ports = serialport::available_ports().context("could not list serial ports")?;
    let usb: Vec<_> = ports
        .iter()
        .filter_map(|p| match &p.port_type {
            SerialPortType::UsbPort(u) => Some((p.port_name.clone(), u.vid)),
            _ => None,
        })
        .collect();

    // Prefer an Espressif device, then common USB-UART bridges, then any USB serial port.
    let tiers: [&dyn Fn(u16) -> bool; 3] = [
        &|v| v == VID_ESPRESSIF,
        &|v| matches!(v, VID_SILABS | VID_WCH | VID_FTDI),
        &|_| true,
    ];
    for tier in tiers {
        let found: Vec<_> = usb.iter().filter(|(_, v)| tier(*v)).map(|(n, _)| n.clone()).collect();
        match found.len() {
            0 => continue,
            1 => return Ok(found.into_iter().next().unwrap()),
            _ => bail!(
                "several possible ports found: {}\nPick one with --port (run `bootldr-host ports` to see them all)",
                found.join(", ")
            ),
        }
    }
    bail!(
        "no USB serial port found. Is the board plugged in? \
         Run `bootldr-host ports` to see what is available, then use --port"
    )
}

// ---- the link ---------------------------------------------------------------

pub enum Reply {
    Ack,
    Nack,
    Timeout,
}

pub struct Link {
    port: Box<dyn SerialPort>,
    name: String,
    printer: DevicePrinter,
    verbose: bool,
}

impl Link {
    pub fn open(name: &str, baud: u32, verbose: bool) -> Result<Link> {
        let port = serialport::new(name, baud)
            .timeout(POLL)
            .open()
            .map_err(|e| open_error(name, e))?;
        let mut link = Link { port, name: name.to_string(), printer: DevicePrinter::default(), verbose };
        // Release both control lines. On ESP boards these drive reset (RTS) and
        // boot-mode (DTR); leaving them asserted can hold the chip in reset.
        // RTS first: on USB-Serial-JTAG, "RTS on + DTR off" means reset.
        link.port.write_request_to_send(false).ok();
        link.port.write_data_terminal_ready(false).ok();
        // Drop output left over from before we opened the port.
        link.port.clear(serialport::ClearBuffer::Input).ok();
        Ok(link)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Hardware-reset the chip into a normal boot (runs whatever is in flash,
    /// i.e. the student's bootloader), using the RTS line like esptool does.
    pub fn reset(&mut self) -> Result<()> {
        self.port.write_data_terminal_ready(false)?;
        self.port.write_request_to_send(true)?;
        thread::sleep(Duration::from_millis(100));
        self.port.write_request_to_send(false)?;
        Ok(())
    }

    /// Read whatever the device sends for `dur`, printing it.
    pub fn listen(&mut self, dur: Duration) -> Result<()> {
        let end = Instant::now() + dur;
        let mut buf = [0u8; 1024];
        while Instant::now() < end {
            let n = self.read(&mut buf)?;
            self.printer.print(&buf[..n]);
        }
        Ok(())
    }

    /// Print and discard anything already waiting, so an old ACK can't be
    /// mistaken for the reply to the next frame.
    fn drain(&mut self) -> Result<()> {
        let mut buf = [0u8; 1024];
        loop {
            let n = self.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            self.printer.print(&buf[..n]);
        }
    }

    /// Read with the short poll timeout. Returns 0 if nothing arrived.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match self.port.read(buf) {
            Ok(n) => Ok(n),
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted) => Ok(0),
            Err(e) => Err(e).with_context(|| format!("reading from {} failed (board unplugged or reset?)", self.name)),
        }
    }

    /// Write all bytes, waiting up to `timeout` if the device isn't reading
    /// (USB-Serial-JTAG blocks the host when the chip's RX buffer is full).
    pub fn write_all(&mut self, mut data: &[u8], timeout: Duration) -> Result<()> {
        let end = Instant::now() + timeout;
        while !data.is_empty() {
            match self.port.write(data) {
                Ok(0) => {}
                Ok(n) => data = &data[n..],
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e).with_context(|| format!("writing to {} failed", self.name)),
            }
            if !data.is_empty() && Instant::now() >= end {
                bail!("timed out writing to {}: the device is not reading its UART", self.name);
            }
        }
        self.port.flush().ok();
        Ok(())
    }

    /// Wait for ACK or NACK. Every other byte is device log output and is printed.
    pub fn wait_reply(&mut self, timeout: Duration) -> Result<Reply> {
        let end = Instant::now() + timeout;
        let mut buf = [0u8; 1024];
        loop {
            let n = self.read(&mut buf)?;
            let got = &buf[..n];
            if let Some(i) = got.iter().position(|&b| b == ACK || b == NACK) {
                self.printer.print(&got[..i]);
                self.printer.print(&got[i + 1..]);
                return Ok(if got[i] == ACK { Reply::Ack } else { Reply::Nack });
            }
            self.printer.print(got);
            if Instant::now() >= end {
                return Ok(Reply::Timeout);
            }
        }
    }

    /// Send one frame and wait for its reply (no retries).
    pub fn exchange(&mut self, cmd: Cmd, payload: &[u8], timeout: Duration) -> Result<Reply> {
        self.drain()?;
        let frame = encode_frame(cmd, payload);
        if self.verbose {
            host!("-> {} ({} byte payload): {}", cmd.name(), payload.len(), hex_preview(&frame));
        }
        self.write_all(&frame, timeout)?;
        let reply = self.wait_reply(timeout)?;
        if self.verbose {
            let r = match reply {
                Reply::Ack => "ACK",
                Reply::Nack => "NACK",
                Reply::Timeout => "no reply",
            };
            host!("<- {r}");
        }
        Ok(reply)
    }

    /// Send a frame, retrying on NACK or timeout. Errors if it never gets an ACK.
    pub fn send(&mut self, cmd: Cmd, payload: &[u8], timeout: Duration, retries: u32, what: &str) -> Result<()> {
        for attempt in 0..=retries {
            match self.exchange(cmd, payload, timeout)? {
                Reply::Ack => return Ok(()),
                Reply::Nack => host!("{what}: device sent NACK (attempt {}/{})", attempt + 1, retries + 1),
                Reply::Timeout => host!(
                    "{what}: no reply within {:.1}s (attempt {}/{})",
                    timeout.as_secs_f32(),
                    attempt + 1,
                    retries + 1
                ),
            }
        }
        bail!("{what}: device did not ACK after {} attempts", retries + 1)
    }

    /// Split into a reader and a writer for interactive use.
    pub fn try_clone_port(&self) -> Result<Box<dyn SerialPort>> {
        self.port.try_clone().context("could not clone serial port handle")
    }

    pub fn print_device(&mut self, bytes: &[u8]) {
        self.printer.print(bytes)
    }

    pub fn read_some(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.read(buf)
    }
}

fn hex_preview(bytes: &[u8]) -> String {
    const MAX: usize = 24;
    let mut s: Vec<String> = bytes.iter().take(MAX).map(|b| format!("{b:02x}")).collect();
    if bytes.len() > MAX {
        s.push(format!("... (+{} bytes)", bytes.len() - MAX));
    }
    s.join(" ")
}

fn open_error(name: &str, e: serialport::Error) -> anyhow::Error {
    let mut msg = format!("could not open {name}: {e}");
    let text = e.to_string().to_lowercase();
    if text.contains("permission") || text.contains("access is denied") || text.contains("busy") {
        if cfg!(windows) {
            msg.push_str("\nHint: another program (Arduino IDE, PuTTY, espflash monitor...) may have the port open. Close it and try again.");
        } else {
            msg.push_str(
                "\nHint: another program may have the port open (e.g. `espflash monitor`), \
                 or your user lacks permission. On Linux add yourself to the serial group, then log out and back in:\n  \
                 Fedora/Ubuntu/Debian:  sudo usermod -aG dialout $USER\n  \
                 Arch:                  sudo usermod -aG uucp $USER",
            );
        }
    } else if text.contains("not found") || text.contains("no such file") || text.contains("cannot find") {
        msg.push_str("\nHint: run `bootldr-host ports` to see available ports.");
    }
    anyhow::anyhow!(msg)
}
