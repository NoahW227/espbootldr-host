mod link;
mod protocol;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{ArgGroup, Parser, Subcommand, ValueEnum};

use link::{Link, Reply};
use protocol::{data_payload, start_payload, Cmd, DATA_HEADER_LEN, MAX_PAYLOAD};

/// Talk to an ESP32 bootloader over UART.
///
/// Device output that isn't part of the protocol is printed to stdout.
/// Messages from this tool go to stderr and start with "[host]".
#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Serial port, e.g. COM3, /dev/ttyACM0, /dev/ttyUSB0. Found automatically if omitted.
    #[arg(short, long, global = true, env = "BOOTLDR_PORT")]
    port: Option<String>,

    /// Baud rate. Ignored by the ESP's built-in USB-Serial-JTAG port, but
    /// must match the bootloader when using a USB-UART chip.
    #[arg(short, long, global = true, default_value_t = 115200, env = "BOOTLDR_BAUD")]
    baud: u32,

    /// Print every frame sent and every reply.
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List USB serial ports.
    Ports {
        /// Also show non-USB ports (e.g. built-in COM1, /dev/ttyS*).
        #[arg(long)]
        all: bool,
    },

    /// Reset the board (it will boot whatever is in flash).
    Reset {
        /// Keep printing device output for this many seconds afterwards.
        #[arg(long, default_value_t = 2.0)]
        listen: f64,
    },

    /// Send HELLO until the bootloader ACKs it.
    Ping {
        /// Reset the board first.
        #[arg(long)]
        reset: bool,
        /// Give up after this many seconds.
        #[arg(long, default_value_t = 10.0)]
        wait: f64,
    },

    /// Send a firmware image to the bootloader (HELLO, START, DATA..., END, BOOT).
    Flash {
        /// Raw binary image to send.
        file: PathBuf,
        /// Reset the board first.
        #[arg(long)]
        reset: bool,
        /// Seconds to keep sending HELLO while waiting for the bootloader.
        #[arg(long, default_value_t = 10.0)]
        wait: f64,
        /// Data bytes per DATA frame.
        #[arg(long, default_value_t = 1024, value_parser = clap::value_parser!(u32).range(1..=(MAX_PAYLOAD - DATA_HEADER_LEN) as i64))]
        chunk: u32,
        /// Seconds to wait for each ACK.
        #[arg(long, default_value_t = 5.0)]
        timeout: f64,
        /// Seconds to wait for the START ACK (the bootloader may erase flash first).
        #[arg(long, default_value_t = 30.0)]
        start_timeout: f64,
        /// Times to resend a frame after a NACK or timeout.
        #[arg(long, default_value_t = 3)]
        retries: u32,
        /// Don't send BOOT at the end.
        #[arg(long)]
        no_boot: bool,
        /// Send a deliberately wrong SHA-256 in START, to test that the
        /// bootloader rejects the image (END should get a NACK).
        #[arg(long)]
        wrong_hash: bool,
        /// Open the serial monitor when done.
        #[arg(short, long)]
        monitor: bool,
    },

    /// Send raw bytes, without any framing, and show what comes back.
    #[command(group(ArgGroup::new("data").required(true).args(["text", "hex", "file"])))]
    Send {
        /// Text to send (use --newline to append "\n").
        #[arg(long)]
        text: Option<String>,
        /// Hex bytes to send, e.g. "a5 5a 01 00 00" or "a55a010000".
        #[arg(long)]
        hex: Option<String>,
        /// File whose bytes are sent as-is.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Append a newline to --text.
        #[arg(short, long)]
        newline: bool,
        /// Seconds to keep printing device output afterwards.
        #[arg(long, default_value_t = 2.0)]
        listen: f64,
    },

    /// Print device output; lines you type are sent to the device. Ctrl-C to quit.
    Monitor {
        /// Reset the board first.
        #[arg(long)]
        reset: bool,
        /// Line ending added to each line you type.
        #[arg(long, value_enum, default_value_t = LineEnding::Lf)]
        line_ending: LineEnding,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum LineEnding {
    Lf,
    Crlf,
    Cr,
    None,
}

impl LineEnding {
    fn bytes(self) -> &'static [u8] {
        match self {
            LineEnding::Lf => b"\n",
            LineEnding::Crlf => b"\r\n",
            LineEnding::Cr => b"\r",
            LineEnding::None => b"",
        }
    }
}

fn main() {
    let cli = Cli::parse();
    let result = run(cli);
    link::end_device_line();
    if let Err(e) = result {
        eprintln!("[host] error: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    if let Command::Ports { all } = cli.cmd {
        return link::list_ports(all);
    }
    let port = link::choose_port(cli.port.as_deref())?;
    let mut link = Link::open(&port, cli.baud, cli.verbose)?;
    host!("using {} at {} baud", link.name(), cli.baud);

    match cli.cmd {
        Command::Ports { .. } => unreachable!(),
        Command::Reset { listen } => {
            link.reset()?;
            host!("board reset");
            link.listen(secs(listen))?;
        }
        Command::Ping { reset, wait } => {
            if reset {
                link.reset()?;
            }
            connect(&mut link, secs(wait))?;
        }
        Command::Flash { file, reset, wait, chunk, timeout, start_timeout, retries, no_boot, wrong_hash, monitor } => {
            let image = std::fs::read(&file).with_context(|| format!("could not read {}", file.display()))?;
            if image.is_empty() {
                bail!("{} is empty", file.display());
            }
            if image.len() > u32::MAX as usize {
                bail!("{} is too large", file.display());
            }
            if reset {
                link.reset()?;
            }
            connect(&mut link, secs(wait))?;
            let opts = FlashOpts { chunk: chunk as usize, timeout: secs(timeout), start_timeout: secs(start_timeout), retries, wrong_hash };
            flash(&mut link, &image, &opts)?;
            if !no_boot && !wrong_hash {
                link.send(Cmd::Boot, &[], secs(timeout), retries, "BOOT")?;
                host!("BOOT acknowledged");
            }
            if monitor {
                run_monitor(link, LineEnding::Lf)?;
            }
        }
        Command::Send { text, hex, file, newline, listen } => {
            let mut bytes = if let Some(t) = text {
                t.into_bytes()
            } else if let Some(h) = hex {
                parse_hex(&h)?
            } else {
                let f = file.unwrap();
                std::fs::read(&f).with_context(|| format!("could not read {}", f.display()))?
            };
            if newline {
                bytes.push(b'\n');
            }
            link.write_all(&bytes, secs(5.0))?;
            host!("sent {} bytes", bytes.len());
            link.listen(secs(listen))?;
        }
        Command::Monitor { reset, line_ending } => {
            if reset {
                link.reset()?;
            }
            run_monitor(link, line_ending)?;
        }
    }
    Ok(())
}

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s.max(0.0))
}

/// Keep sending HELLO until the bootloader answers. This lets the user start
/// the tool first and then reset/plug in the board.
fn connect(link: &mut Link, wait: Duration) -> Result<()> {
    host!("waiting for bootloader (sending HELLO, up to {:.0}s)...", wait.as_secs_f64());
    let end = Instant::now() + wait;
    loop {
        match link.exchange(Cmd::Hello, &[], Duration::from_millis(250))? {
            Reply::Ack => {
                host!("bootloader answered HELLO");
                return Ok(());
            }
            Reply::Nack => host!("HELLO got NACK, retrying"),
            Reply::Timeout => {}
        }
        if Instant::now() >= end {
            bail!(
                "no ACK to HELLO after {:.0}s. Is your bootloader running and reading the same UART? \
                 Try --reset, or `bootldr-host monitor` to see what the board prints.",
                wait.as_secs_f64()
            );
        }
    }
}

struct FlashOpts {
    chunk: usize,
    timeout: Duration,
    start_timeout: Duration,
    retries: u32,
    wrong_hash: bool,
}

fn flash(link: &mut Link, image: &[u8], opts: &FlashOpts) -> Result<()> {
    let &FlashOpts { chunk, timeout, start_timeout, retries, wrong_hash } = opts;
    let mut hash = protocol::sha256(image);
    host!("image: {} bytes, SHA-256 {}", image.len(), protocol::hex(&hash));
    if wrong_hash {
        hash[0] ^= 0xFF;
        host!("--wrong-hash: sending SHA-256 {} instead; END should be rejected", protocol::hex(&hash));
    }

    link.send(Cmd::Start, &start_payload(image.len() as u32, &hash), start_timeout, retries, "START")?;

    let started = Instant::now();
    let total = image.len();
    let mut next_report = 10;
    for (i, piece) in image.chunks(chunk).enumerate() {
        let offset = i * chunk;
        let what = format!("DATA at offset {offset}");
        link.send(Cmd::Data, &data_payload(offset as u32, piece), timeout, retries, &what)?;
        let done = offset + piece.len();
        let pct = done * 100 / total;
        if pct >= next_report || done == total {
            host!("sent {done}/{total} bytes ({pct}%)");
            next_report = pct / 10 * 10 + 10;
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    host!("transfer took {elapsed:.1}s ({:.1} KiB/s)", total as f64 / 1024.0 / elapsed.max(0.001));

    // Same retry rule as every other frame, but the outcome is reported
    // differently: with --wrong-hash, a NACK is the correct answer.
    let mut got_nack = false;
    for attempt in 1..=retries + 1 {
        match link.exchange(Cmd::End, &[], timeout)? {
            Reply::Ack if wrong_hash => {
                bail!("END was ACKed even though the SHA-256 was wrong: the bootloader is not checking the hash")
            }
            Reply::Ack => {
                host!("END acknowledged: device verified the image");
                return Ok(());
            }
            Reply::Nack => {
                got_nack = true;
                if !wrong_hash {
                    host!("END: device sent NACK (attempt {attempt}/{})", retries + 1);
                }
            }
            Reply::Timeout => host!("END: no reply within {:.1}s (attempt {attempt}/{})", timeout.as_secs_f32(), retries + 1),
        }
    }
    match (got_nack, wrong_hash) {
        (true, true) => {
            host!("END rejected as expected: the bootloader caught the wrong hash");
            Ok(())
        }
        (true, false) => bail!("the device rejected END: the size or SHA-256 of what it received doesn't match"),
        (false, _) => bail!("END: device did not reply after {} attempts", retries + 1),
    }
}

fn run_monitor(mut link: Link, line_ending: LineEnding) -> Result<()> {
    host!("monitor: device output below. Type a line and press Enter to send it. Ctrl-C to quit.");
    let mut writer = link.try_clone_port()?;
    let ending = line_ending.bytes();
    thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            let mut bytes = line.into_bytes();
            bytes.extend_from_slice(ending);
            if writer.write_all(&bytes).and_then(|_| writer.flush()).is_err() {
                host!("could not write to the device");
                break;
            }
        }
    });
    let mut buf = [0u8; 1024];
    loop {
        let n = link.read_some(&mut buf)?;
        link.print_device(&buf[..n]);
    }
}

fn parse_hex(s: &str) -> Result<Vec<u8>> {
    let digits: String = s
        .split(|c: char| c.is_whitespace() || c == ',' || c == ':')
        .map(|t| t.trim_start_matches("0x").trim_start_matches("0X"))
        .collect();
    if digits.len() % 2 != 0 {
        bail!("hex string has an odd number of digits");
    }
    (0..digits.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).with_context(|| format!("bad hex byte '{}'", &digits[i..i + 2])))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_hex;

    #[test]
    fn hex_formats() {
        assert_eq!(parse_hex("a5 5a 01").unwrap(), [0xa5, 0x5a, 0x01]);
        assert_eq!(parse_hex("A55A01").unwrap(), [0xa5, 0x5a, 0x01]);
        assert_eq!(parse_hex("0xa5,0x5a").unwrap(), [0xa5, 0x5a]);
        assert!(parse_hex("a5 5").is_err());
        assert!(parse_hex("zz").is_err());
    }
}
