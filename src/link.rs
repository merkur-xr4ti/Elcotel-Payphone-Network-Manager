//! Calling a payphone for real: a Hayes modem on a serial port (a real modem, or the
//! Virtual SIP Modem through a com0com pair) or on a TCP port (the Virtual SIP Modem's
//! network port), then the PNM Plus session with the phone.
//!
//! The PNM wire protocol, as PNM Plus 2.2 sends it (decompiled CommCtl module) and as the
//! Elcotel Series 5 firmware accepts it (checked against the firmware in the Elcotel emulator):
//!
//!   command   PC: 02 <cmd> 03
//!   logon     PC: 02 <station id digits as values 0-9> 03          phone: 07
//!   password  PC: 02 90 03                                         phone: 06
//!             PC: <len lo> <len hi> <ANI 7 digits> 01 <min hour wday day month year BCD>
//!                 <enc(len)> <enc(8 password chars)> <enc(sum)> <sum>   phone: 06 (15 = refused)
//!   queries   PC: 02 <cmd> 03     phone: 06 <len lo> <len hi> <data> <sum>
//!   rate file PC: 02 A3 03 / 06, frame(52-byte header) / 06, then per block of the packed
//!             body: 02 A3 03 / 06, frame(block) / 06; the last block ends 00 00
//!   store     PC: 02 29 03        phone: 06 ... 0B (stored in EEPROM) or 0C (refused)
//!   reload    PC: 02 08 03        phone: 06
//!   hang up   PC: 02 01 03
//!
//! Reply layouts (offsets into <data>) come from how PNM Plus reads them: versions
//! (CommCtlMfunbGetFonVers), status = cashbox, alarms, clock and totalizer (fn2132),
//! call counters (sub2033), SMDR call records (CommCtlMfunbRetrieveSMDR).

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const STX: u8 = 0x02;
pub const ETX: u8 = 0x03;
pub const ACK: u8 = 0x06;
pub const LOGON_OK: u8 = 0x07;
pub const STORED: u8 = 0x0B;
pub const NOT_STORED: u8 = 0x0C;
pub const NAK: u8 = 0x15;

/// The PNM command bytes. The first five are confirmed with the phone's firmware; the
/// others are filled in from probing the firmware and can be changed in Modem settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PnmCodes {
    pub password: u8,
    pub download: u8,
    pub store: u8,
    pub reload: u8,
    pub hangup: u8,
    pub versions: Option<u8>,
    pub status: Option<u8>,
    pub counters: Option<u8>,
    pub smdr_header: Option<u8>,
    pub smdr_block: Option<u8>,
    pub get_time: Option<u8>,
    pub set_time: Option<u8>,
    pub ram_image: Option<u8>,
    /// Reads the status without clearing anything in the phone (see `Op::Status`).
    pub status_peek: Option<u8>,
    pub set_totalizer: Option<u8>,
    pub clear_alarms: Option<u8>,
}

/// Defaults from probing the stock Series 5 firmware (PCM 05.04.04) one command at a time:
/// 09 clock, 13 versions, 20 status, 21 call counters and 25 a 507-byte data block answer
/// with framed data. 0D and 0E are the SMDR header and block requests (routines A370 and A406:
/// up to 8 records of 64 bytes a block, 0F when there are none left, and only then does the
/// phone erase them). The others come from the same command table (C3C9): A0 is the status
/// without its side effects, 91 sets the totalizer (A2F7 writes B132-B135), 28 clears the
/// alarms (A284). 89 sets the clock (A2EE), but the logon already does that (bit 0 of its
/// flags byte), so `set_time` stays blank.
impl Default for PnmCodes {
    fn default() -> Self {
        PnmCodes {
            password: 0x90,
            download: 0xA3,
            store: 0x29,
            reload: 0x08,
            hangup: 0x01,
            versions: Some(0x13),
            status: Some(0x20),
            counters: Some(0x21),
            smdr_header: Some(0x0D),
            smdr_block: Some(0x0E),
            get_time: Some(0x09),
            set_time: None,
            ram_image: Some(0x25),
            status_peek: Some(0xA0),
            set_totalizer: Some(0x91),
            clear_alarms: Some(0x28),
        }
    }
}

/// Pause between the modem's CONNECT and the logon (PNM Plus: 0.5 s + 3 s).
pub const CONNECT_SETTLE: Duration = Duration::from_millis(3500);

/// What the firmware answers to a command it doesn't have.
pub const UNKNOWN_CMD: u8 = 0x18;
/// "Nothing to send" (no call records).
pub const NOTHING: u8 = 0x0F;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Default)]
pub enum Connection {
    /// No longer offered; kept so older saved settings still load (treated as Serial).
    Simulated,
    /// A Hayes modem on a serial port (COMx).
    #[default]
    Serial,
    /// A modem reached over TCP (the Virtual SIP Modem's network port).
    Tcp,
    /// The built-in SIP modem (as in Telelink Rewritten): calls over SIP with modem tones.
    Sip,
}

impl Connection {
    /// Old saved settings may still say Simulated, which is no longer offered: use the serial modem.
    pub fn or_serial(self) -> Connection {
        if self == Connection::Simulated {
            Connection::Serial
        } else {
            self
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Connection::Simulated => "Simulated (no modem)",
            Connection::Serial => "Modem on a serial port",
            Connection::Tcp => "Modem on a network port (TCP)",
            Connection::Sip => "Built-in SIP modem",
        }
    }
}

/// Everything a call needs, copied from the settings and the phone's record.
#[derive(Clone, Debug)]
pub struct CallSetup {
    pub connection: Connection,
    pub serial_port: String,
    pub baud: u32,
    pub tcp_addr: String,
    pub init: Vec<String>,
    pub dial_command: String,
    pub target: String,
    pub connect_timeout: u32,
    pub station_id: String,
    pub password: String,
    pub ani: String,
    /// Have the phone set its clock from the time in the password message (flags bit 0).
    pub set_clock: bool,
    pub codes: PnmCodes,
    /// The SIP account, for the built-in SIP modem (or why there isn't one).
    pub sip: Result<crate::sip::SipConfig, String>,
}

/// One thing to do while connected.
#[derive(Clone, Debug)]
pub enum Op {
    Versions,
    Status,
    Counters,
    Smdr,
    GetTime,
    SetTime,
    SendRates {
        name: String,
        bytes: Vec<u8>,
    },
    /// A speed-dial file (.S94 layout, see `speed_dial_file`).
    SendSpeedDial {
        name: String,
        bytes: Vec<u8>,
    },
    /// A program (firmware update) file; `phone_version` is the version the phone reported.
    SendProgram {
        name: String,
        bytes: Vec<u8>,
        phone_version: String,
    },
    /// A voice file: a 168-byte-header file that names where in the phone's battery RAM it
    /// goes (see `memory_file_info`), sent as PNM sends its voice files.
    SendVoice {
        name: String,
        bytes: Vec<u8>,
    },
    /// Have the phone call `number` when one of `alarms` is raised (options C984 and
    /// CAC5-CAC9), then store its settings.
    SetCallHome {
        number: String,
        alarms: Vec<u8>,
    },
    /// Set the phone's totalizer, in nickels.
    SetTotalizer(u32),
    ClearAlarms,
    /// Check how well the line carries data to the phone (changes nothing in it).
    LineTest,
    Store,
    RamImage,
    Raw(u8),
}

impl Op {
    pub fn label(&self) -> String {
        match self {
            Op::Versions => "software versions".into(),
            Op::Status => "status (cashbox, alarms, totalizer)".into(),
            Op::Counters => "call counters".into(),
            Op::Smdr => "call records (SMDR)".into(),
            Op::GetTime => "phone clock".into(),
            Op::SetTime => "set the phone's clock".into(),
            Op::SendRates { name, .. } => format!("rate file {name}"),
            Op::SendSpeedDial { name, .. } => format!("speed dial file {name}"),
            Op::SendProgram { name, .. } => format!("program file {name}"),
            Op::SendVoice { name, .. } => format!("voice file {name}"),
            Op::SetCallHome { number, .. } => format!("call home to {number}"),
            Op::SetTotalizer(n) => format!("set the totalizer to ${:.2}", *n as f64 * 0.05),
            Op::ClearAlarms => "clear the alarms".into(),
            Op::LineTest => "line test".into(),
            Op::Store => "store settings in EEPROM".into(),
            Op::RamImage => "phone data block (RAM image)".into(),
            Op::Raw(c) => format!("command {c:02X}"),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Versions {
    pub program: String,
    pub chip: String,
    pub serial: String,
    pub model_code: String,
}

#[derive(Clone, Debug, Default)]
pub struct PhoneStatus {
    pub cashbox: f64,
    pub last_collected: f64,
    pub totalizer: f64,
    /// The totalizer's four bytes as they came (nickels, low byte first).
    pub totalizer_raw: u32,
    pub alarms: Vec<u8>,
    pub clock: String,
}

/// More than any payphone takes in its life. A phone whose totalizer was never set holds
/// whatever its memory started with, which reads as many millions of dollars.
pub const TOTALIZER_LIMIT: f64 = 1_000_000.0;

impl PhoneStatus {
    /// False when the phone's totalizer has plainly never been set.
    pub fn totalizer_is_set(&self) -> bool {
        self.totalizer <= TOTALIZER_LIMIT
    }
}

#[derive(Clone, Debug, Default)]
pub struct SmdrRecord {
    pub dialed: String,
    pub date: String,
    pub duration_secs: u32,
    pub price: u32,
    pub call_type: u8,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub result: String,
    pub connected: bool,
    pub logged_on: bool,
    pub versions: Option<Versions>,
    pub status: Option<PhoneStatus>,
    /// The 101 raw call counters, by call type.
    pub counters: Option<Vec<u32>>,
    pub smdr: Vec<SmdrRecord>,
    pub smdr_done: bool,
    pub clock: Option<String>,
    pub clock_set: bool,
    pub rates_sent: Option<String>,
    pub speed_dial_sent: Option<String>,
    pub program_sent: Option<String>,
    pub voice_sent: Option<String>,
    pub stored: Option<bool>,
    pub raw: Vec<(u8, Vec<u8>)>,
    pub ram_image: Option<Vec<u8>>,
    pub skipped: Vec<String>,
    /// The totalizer was set to this, and read back the same.
    pub totalizer_set: Option<f64>,
    pub alarms_cleared: bool,
    pub line_test: Option<String>,
    /// The call failed in a way another try may well get past (the line, not the phone's no).
    pub worth_redialing: bool,
    /// The phone's line was busy. Busy calls don't use up redials.
    pub busy: bool,
    /// Wait at least this many seconds before dialing again: after a download stopped by a bad
    /// line the phone keeps the line for about 30 s before it hangs up.
    pub redial_after: u64,
    /// The phone now calls this number home (with the alarms that make it).
    pub call_home_set: Option<(String, Vec<u8>)>,
    /// A call home: the station id the calling phone gave.
    pub caller_id: Option<String>,
    /// A call home: the saved phone with that station id.
    pub caller_ani: Option<String>,
}

pub enum LinkEvent {
    Log(String),
    Status(String),
    Done(Box<Report>),
}

// ------------------------------------------------------------------ wire

pub trait Wire: Send {
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    /// Whatever arrives within `wait` (empty when nothing does).
    fn recv(&mut self, wait: Duration) -> std::io::Result<Vec<u8>>;
    /// Drop the line (DTR off) where the connection can.
    fn drop_line(&mut self) {}
}

struct SerialWire {
    port: Box<dyn serialport::SerialPort>,
}

impl Wire for SerialWire {
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.port.write_all(bytes)?;
        self.port.flush()
    }
    fn recv(&mut self, wait: Duration) -> std::io::Result<Vec<u8>> {
        let end = Instant::now() + wait;
        let mut out = Vec::new();
        let mut buf = [0u8; 512];
        loop {
            match self.port.read(&mut buf) {
                Ok(n) if n > 0 => {
                    out.extend_from_slice(&buf[..n]);
                    // keep reading what is already there
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => return Err(e),
            }
            if !out.is_empty() || Instant::now() >= end {
                return Ok(out);
            }
        }
    }
    fn drop_line(&mut self) {
        let _ = self.port.write_data_terminal_ready(false);
        std::thread::sleep(Duration::from_millis(600));
        let _ = self.port.write_data_terminal_ready(true);
    }
}

struct TcpWire {
    s: std::net::TcpStream,
}

impl Wire for TcpWire {
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.s.write_all(bytes)?;
        self.s.flush()
    }
    fn recv(&mut self, wait: Duration) -> std::io::Result<Vec<u8>> {
        let end = Instant::now() + wait;
        let mut out = Vec::new();
        let mut buf = [0u8; 512];
        loop {
            match self.s.read(&mut buf) {
                Ok(0) => {
                    if out.is_empty() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "the modem closed the network connection",
                        ));
                    }
                    return Ok(out);
                }
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    continue;
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
            if !out.is_empty() || Instant::now() >= end {
                return Ok(out);
            }
        }
    }
}

/// The built-in SIP modem, driven with AT commands like the others.
struct SipWire {
    m: crate::sip::SipModem,
}

impl Wire for SipWire {
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.m.write(bytes);
        Ok(())
    }
    fn recv(&mut self, wait: Duration) -> std::io::Result<Vec<u8>> {
        let end = Instant::now() + wait;
        loop {
            let b = self.m.read();
            if !b.is_empty() || Instant::now() >= end {
                return Ok(b);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

pub fn open_wire(setup: &CallSetup) -> Result<Box<dyn Wire>, String> {
    match setup.connection {
        Connection::Sip => {
            let cfg = setup.sip.clone()?;
            if cfg.server.trim().is_empty() || cfg.user.trim().is_empty() {
                return Err("No SIP account: fill in the server and user name in Modem Settings".into());
            }
            Ok(Box::new(SipWire {
                m: crate::sip::SipModem::start(cfg),
            }))
        }
        Connection::Serial => {
            let port = serialport::new(setup.serial_port.trim(), setup.baud.max(300))
                .data_bits(serialport::DataBits::Eight)
                .parity(serialport::Parity::None)
                .stop_bits(serialport::StopBits::One)
                .flow_control(serialport::FlowControl::None)
                .timeout(Duration::from_millis(40))
                .open()
                .map_err(|e| format!("Could not open {}: {}", setup.serial_port, e))?;
            let mut w = SerialWire { port };
            let _ = w.port.write_data_terminal_ready(true);
            let _ = w.port.write_request_to_send(true);
            Ok(Box::new(w))
        }
        Connection::Tcp => {
            use std::net::ToSocketAddrs;
            let addr = setup
                .tcp_addr
                .trim()
                .to_socket_addrs()
                .map_err(|e| format!("Bad modem address {}: {}", setup.tcp_addr, e))?
                .next()
                .ok_or_else(|| format!("Bad modem address {}", setup.tcp_addr))?;
            let s = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| {
                format!(
                    "Could not reach the modem at {}: {} (is its network port turned on?)",
                    setup.tcp_addr, e
                )
            })?;
            let _ = s.set_nodelay(true);
            let _ = s.set_read_timeout(Some(Duration::from_millis(40)));
            Ok(Box::new(TcpWire { s }))
        }
        Connection::Simulated => Err("No connection chosen: pick one in Modem Settings".into()),
    }
}

// ------------------------------------------------------------------ framing

pub fn frame(data: &[u8]) -> Vec<u8> {
    let n = data.len();
    let mut v = vec![(n % 256) as u8, (n / 256) as u8];
    v.extend_from_slice(data);
    let sum: u32 = data.iter().map(|b| *b as u32).sum();
    v.push((sum % 256) as u8);
    v
}

/// PNM's password byte coding (fn21DD): invert, then rotate right by one bit.
pub fn enc(x: u8) -> u8 {
    let v = 255 - x;
    (v >> 1) | ((v & 1) << 7)
}

pub fn bcd(x: u32) -> u8 {
    (((x / 10) % 10) * 16 + x % 10) as u8
}

fn unbcd(b: u8) -> u32 {
    (b >> 4) as u32 * 10 + (b & 15) as u32
}

/// The phone's clock as PNM sends it: minute, hour, weekday (Sunday = 1), day, month, year, BCD.
pub fn clock_bytes(t: chrono::NaiveDateTime) -> [u8; 6] {
    use chrono::{Datelike, Timelike};
    [
        bcd(t.minute()),
        bcd(t.hour()),
        t.weekday().number_from_sunday() as u8,
        bcd(t.day()),
        bcd(t.month()),
        bcd((t.year() % 100) as u32),
    ]
}

/// Six clock bytes (minute, hour, weekday, day, month, year, BCD) as text.
fn clock_text(d: &[u8]) -> String {
    if d.len() < 6 {
        return String::new();
    }
    let y = unbcd(d[5]);
    let year = if y > 50 { 1900 + y } else { 2000 + y };
    format!(
        "{year:04}-{:02}-{:02} {:02}:{:02}",
        unbcd(d[4]),
        unbcd(d[3]),
        unbcd(d[1]),
        unbcd(d[0])
    )
}

/// The reply to the clock command (09), BCD: minute, hour, weekday, day, month, year, as a real
/// Series 5 (05.09.00) sends it and PNM reads it. A seventh byte in front (the seconds) is
/// taken too.
pub fn decode_clock(d: &[u8]) -> Option<chrono::NaiveDateTime> {
    if d.len() == 6 {
        let mut with_seconds = vec![0u8];
        with_seconds.extend_from_slice(d);
        return decode_clock(&with_seconds);
    }
    if d.len() < 7 {
        return None;
    }
    let y = unbcd(d[6]);
    let year = if y > 50 { 1900 + y } else { 2000 + y };
    chrono::NaiveDate::from_ymd_opt(year as i32, unbcd(d[5]), unbcd(d[4]))?.and_hms_opt(
        unbcd(d[2]),
        unbcd(d[1]),
        unbcd(d[0]),
    )
}

/// Bit 0 of the byte after the ANI in the password message: the phone sets its clock
/// from the time in that message (firmware A12F -> D2C3; the seconds start at 00).
pub const LOGON_SET_CLOCK: u8 = 0x01;

// ------------------------------------------------------------------ speed dial

/// Where a speed-dial file's packed body starts (PNM's .S94 files have a 168-byte header).
pub const SPEED_BODY_START: usize = 168;
/// The header frame sent before a speed-dial file's blocks is this long.
pub const SPEED_HEADER_LEN: usize = 109;
/// Header start the firmware's download command (A3) takes as a speed-dial table: byte 1 =
/// 35h and byte 2 = 3 (the table at BA0E), bytes 4-5 = the unpacked length (850 = 50 x 17).
pub const SPEED_DIAL_HEADER: [u8; 6] = [0x00, 0x35, 0x03, 0x00, 0x52, 0x03];
/// Speed dials are codes *20 to *69.
pub const SPEED_CODES: std::ops::RangeInclusive<u32> = 20..=69;
/// The most digits a speed-dial number holds.
pub const SPEED_MAX_DIGITS: usize = 11;

/// A speed-dial code as typed ("20", "*20"), when it is one the phone has.
pub fn speed_code(s: &str) -> Option<u32> {
    let n: u32 = s.trim().trim_start_matches('*').trim().parse().ok()?;
    SPEED_CODES.contains(&n).then_some(n)
}

/// The digits of a speed-dial number as the phone keeps them (0-9, 11 = *, 12 = #);
/// spaces, dashes, brackets and dots are ignored. Err names the first character it can't dial.
pub fn speed_digits(number: &str) -> Result<Vec<u8>, String> {
    let mut d = Vec::new();
    for c in number.chars() {
        match c {
            '0'..='9' => d.push(c as u8 - b'0'),
            '*' => d.push(11),
            '#' => d.push(12),
            ' ' | '-' | '(' | ')' | '.' => {}
            _ => return Err(format!("'{c}' can't be dialed (only digits, * and #)")),
        }
    }
    if d.len() > SPEED_MAX_DIGITS {
        return Err(format!(
            "{} digits; the phone holds at most {SPEED_MAX_DIGITS}",
            d.len()
        ));
    }
    Ok(d)
}

/// A speed-dial file as PNM's editor saves it (EditMsubSaveSpeedDial): a 168-byte header,
/// then 50 entries of 17 bytes for codes *20-*69, packed with zero runs as `00 n`. Entry:
/// digit count, 11 digit bytes, then the initial rate (5-cent units, 244 = the rate file's
/// charge), initial period, additional rate, additional period and rate category (1 = local).
pub fn speed_dial_file(entries: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = SPEED_DIAL_HEADER.to_vec();
    out.resize(SPEED_BODY_START, 0);
    let mut body = Vec::with_capacity(850);
    for code in SPEED_CODES {
        match entries.iter().find(|e| e.0 == code) {
            Some((_, d)) if !d.is_empty() => {
                let d = &d[..d.len().min(SPEED_MAX_DIGITS)];
                body.push(d.len() as u8);
                body.extend_from_slice(d);
                body.resize(body.len() + SPEED_MAX_DIGITS - d.len(), 0);
                body.extend_from_slice(&[244, 0, 0, 0, 1]);
            }
            _ => {
                body.resize(body.len() + 12, 0);
                body.extend_from_slice(&[244, 0, 0, 0, 0]);
            }
        }
    }
    out.extend(pack_body(&body));
    out
}

/// Pack a file body as PNM's editors do: each run of zero bytes becomes `00 n` (n <= 255).
pub fn pack_body(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut zeros = 0u32;
    for &b in body {
        if b == 0 {
            zeros += 1;
            if zeros == 255 {
                out.extend_from_slice(&[0, 255]);
                zeros = 0;
            }
        } else {
            if zeros > 0 {
                out.extend_from_slice(&[0, zeros as u8]);
                zeros = 0;
            }
            out.push(b);
        }
    }
    if zeros > 0 {
        out.extend_from_slice(&[0, zeros as u8]);
    }
    out
}

// ------------------------------------------------------------------ program (firmware) files

/// The phone's answer to a download header it doesn't take (routine A6AF).
pub const BAD_HEADER: u8 = 0x1B;
/// The phone's answer when a file's data runs past the length it expects.
pub const PAST_END: u8 = 0x19;
/// A program file's body, unpacked: 4 KB that go to battery RAM at 38000 (they carry the
/// file's own loader, entered at offset 100h), then 7F00h bytes for the low RAM at 20100.
pub const PROGRAM_FIRST_PART: usize = 0x1000;
pub const PROGRAM_SECOND_PART: usize = 0x7F00;

/// The phone programs whose file receiver (A6AF-ACE0) the stand-in loader was written for; the
/// two are byte for byte the same there. 05.09.00 is custom firmware by the Telesfor payphone
/// project (https://telesfor.org/payphones/doku.php?id=smart).
const STAND_IN_LOADER_VERSIONS: [&str; 2] = ["05.04.04", "05.09.00"];
/// The start of the stand-in loader the Elcotel emulator (and ELCOMPILER) put at 100h of a
/// program file's first part: "bytes left (E02C)? if none, install".
const STAND_IN_LOADER_START: [u8; 6] = [0x2A, 0x2C, 0xE0, 0x7C, 0xB5, 0x28];
/// The earlier stand-in loader drops the receiver's three return addresses and goes on at
/// A901, past the receiver's full-buffer check (A94D).
const OLD_LOADER_RESUME: [u8; 6] = [0xE1, 0xE1, 0xE1, 0x21, 0x01, 0xA9];

/// How a program made with ELCOMPILER sets the board's outputs at its start: XOR A, then 00 to
/// ports A1, A2, A3, A8 and 60. Elcotel's own program keeps port 60 at A1 when idle.
const ELCOMPILER_START: [u8; 11] = [0xAF, 0xD3, 0xA1, 0xD3, 0xA2, 0xD3, 0xA3, 0xD3, 0xA8, 0xD3, 0x60];

/// The app's own receiver for program downloads (its source is `phone/receiver.asm`). It
/// rides in the first block of a program download in place of the file's loader, at 100h of
/// the first part, so the phone runs it at the end of that block, before anything is written
/// to the program memory. It checks itself (a damaged copy hands the block back to the
/// firmware), opens the program memory for writing (latch bit 4), answers `06 52 58` and then
/// takes the program in small packets that each carry a CRC: `W` writes, `C` answers the CRC
/// of an area of the program memory, `E` restarts the phone into the program. A packet that
/// arrives damaged is answered `15 15` and sent again, so a bad line costs a packet, not the
/// call. With nothing whole for about 20 s it restarts the phone by itself. Bytes 2-3 hold the
/// sum of the bytes from 4 on.
const RECEIVER: [u8; 553] = [
    0x18, 0x02, 0xF3, 0x03, 0xC5, 0xD5, 0x21, 0x04, 0xB1, 0x01, 0x25, 0x02, 0x11, 0x00, 0x00, 0x7E, 0x83, 0x5F, 0x30,
    0x01, 0x14, 0x23, 0x0B, 0x78, 0xB1, 0x20, 0xF4, 0x2A, 0x02, 0xB1, 0xB7, 0xED, 0x52, 0xD1, 0xC1, 0x28, 0x0C, 0x3E,
    0x08, 0xED, 0x39, 0x04, 0x21, 0x4D, 0xA9, 0xE5, 0xC3, 0xCE, 0x35, 0xF3, 0x31, 0xF0, 0xBF, 0xAF, 0xED, 0x39, 0x04,
    0x3A, 0x19, 0xE0, 0xF6, 0x10, 0x32, 0x00, 0xBF, 0xCD, 0x3F, 0xB2, 0xCD, 0xBD, 0xB2, 0x3E, 0x06, 0xCD, 0xEC, 0xB2,
    0x3E, 0x52, 0xCD, 0xEC, 0xB2, 0x3E, 0x58, 0xCD, 0xEC, 0xB2, 0x21, 0x90, 0x01, 0x22, 0x02, 0xBF, 0xCD, 0x85, 0xB2,
    0x7A, 0xB7, 0x20, 0x06, 0x7B, 0xFE, 0x03, 0xDA, 0x5C, 0xB1, 0x1B, 0x1B, 0xED, 0x53, 0x04, 0xBF, 0x21, 0x00, 0xB8,
    0xCD, 0x05, 0xB3, 0x21, 0x00, 0xB8, 0xED, 0x5B, 0x04, 0xBF, 0x19, 0x7E, 0xB8, 0xC2, 0xA3, 0xB1, 0x23, 0x7E, 0xB9,
    0xC2, 0xA3, 0xB1, 0xED, 0x43, 0x06, 0xBF, 0x21, 0x90, 0x01, 0x22, 0x02, 0xBF, 0x3A, 0x00, 0xB8, 0xFE, 0x57, 0x28,
    0x17, 0xFE, 0x43, 0xCA, 0xFA, 0xB1, 0xFE, 0x45, 0xCA, 0x1A, 0xB2, 0x3E, 0x15, 0xCD, 0xEC, 0xB2, 0x3E, 0x15, 0xCD,
    0xEC, 0xB2, 0xC3, 0x5C, 0xB1, 0x2A, 0x01, 0xB8, 0xCD, 0x4D, 0xB2, 0xD2, 0xA3, 0xB1, 0xEB, 0x2A, 0x04, 0xBF, 0x01,
    0xFD, 0xFF, 0x09, 0x44, 0x4D, 0x21, 0x03, 0xB8, 0x78, 0xB1, 0x28, 0x2A, 0x7E, 0x23, 0x0B, 0xB7, 0x20, 0x18, 0x78,
    0xB1, 0xCA, 0xA3, 0xB1, 0x7E, 0x23, 0x0B, 0xB7, 0x28, 0xEB, 0xC5, 0x47, 0xAF, 0xCD, 0x64, 0xB2, 0x30, 0x0D, 0x10,
    0xF8, 0xC1, 0x18, 0xDE, 0xCD, 0x64, 0xB2, 0xD2, 0xA3, 0xB1, 0x18, 0xD6, 0xC1, 0xC3, 0xA3, 0xB1, 0xCD, 0x73, 0xB2,
    0xC3, 0x5C, 0xB1, 0x2A, 0x01, 0xB8, 0xCD, 0x4D, 0xB2, 0xD2, 0xA3, 0xB1, 0xED, 0x5B, 0x03, 0xB8, 0xCD, 0x05, 0xB3,
    0xC5, 0xCD, 0x73, 0xB2, 0xC1, 0x78, 0xCD, 0xEC, 0xB2, 0x79, 0xCD, 0xEC, 0xB2, 0xC3, 0x5C, 0xB1, 0xCD, 0x73, 0xB2,
    0x01, 0x00, 0x00, 0xDB, 0xA0, 0x0B, 0x78, 0xB1, 0x20, 0xF9, 0x3E, 0x02, 0x32, 0x00, 0xBF, 0xCD, 0x3F, 0xB2, 0xAF,
    0xED, 0x39, 0x30, 0xED, 0x39, 0x04, 0xED, 0x39, 0x05, 0xED, 0x39, 0x10, 0xC3, 0x00, 0x00, 0x3E, 0x01, 0xD3, 0xA4,
    0x3A, 0x00, 0xBF, 0x32, 0x05, 0x00, 0xAF, 0xD3, 0xA4, 0xC9, 0x7C, 0xFE, 0x80, 0xD0, 0x07, 0x07, 0x07, 0xE6, 0x03,
    0x87, 0xC6, 0x12, 0xED, 0x39, 0x38, 0x7C, 0xE6, 0x1F, 0xF6, 0xE0, 0x67, 0x37, 0xC9, 0xF5, 0xDB, 0xA0, 0x7A, 0xB7,
    0x28, 0x05, 0xF1, 0x12, 0x13, 0x37, 0xC9, 0xF1, 0xB7, 0xC9, 0x3E, 0x06, 0xCD, 0xEC, 0xB2, 0xED, 0x4B, 0x06, 0xBF,
    0x78, 0xCD, 0xEC, 0xB2, 0x79, 0xCD, 0xEC, 0xB2, 0xC9, 0xCD, 0xC6, 0xB2, 0x38, 0x0E, 0x2A, 0x02, 0xBF, 0x2B, 0x22,
    0x02, 0xBF, 0x7C, 0xB5, 0xCA, 0x1D, 0xB2, 0x18, 0xED, 0x21, 0x00, 0xB8, 0x11, 0x00, 0x00, 0x47, 0x7A, 0xFE, 0x02,
    0x30, 0x05, 0x70, 0x23, 0x13, 0x18, 0x0E, 0xE5, 0x2A, 0x02, 0xBF, 0x2B, 0x22, 0x02, 0xBF, 0x7C, 0xB5, 0xE1, 0xCA,
    0x1D, 0xB2, 0xCD, 0xC6, 0xB2, 0x38, 0xE2, 0xC9, 0x06, 0x00, 0xCD, 0xC6, 0xB2, 0xD0, 0x10, 0xFA, 0xC9, 0xC5, 0x01,
    0x70, 0x17, 0xDB, 0xA0, 0xED, 0x38, 0x04, 0x07, 0x38, 0x07, 0x0B, 0x78, 0xB1, 0x20, 0xF3, 0xC1, 0xC9, 0x0F, 0xE6,
    0x70, 0x28, 0x08, 0xED, 0x38, 0x00, 0xE6, 0xF7, 0xED, 0x39, 0x00, 0xED, 0x38, 0x08, 0xC1, 0x37, 0xC9, 0xC5, 0xF5,
    0x01, 0x00, 0x00, 0xDB, 0xA0, 0xED, 0x38, 0x04, 0xE6, 0x02, 0x20, 0x05, 0x0B, 0x78, 0xB1, 0x20, 0xF2, 0xF1, 0xED,
    0x39, 0x06, 0xC1, 0xC9, 0x01, 0xFF, 0xFF, 0x7A, 0xB3, 0xC8, 0xDB, 0xA0, 0x7E, 0xA8, 0x47, 0xD5, 0x16, 0x08, 0xCB,
    0x21, 0xCB, 0x10, 0x30, 0x08, 0x78, 0xEE, 0x10, 0x47, 0x79, 0xEE, 0x21, 0x4F, 0x15, 0x20, 0xEF, 0xD1, 0x23, 0x1B,
    0x18, 0xDF,
];

/// Where a 168-byte-header file (a voice file) lands, read from its header by the firmware's
/// rules for the download command (A3, routine A6AF, the same in 05.04.04 and 05.09.00).
/// Series 5 phones keep their standard prompts in a voice EPROM (27C010) that no download can
/// write: every destination A6AF knows is in the battery RAM (physical 30000-3FFFF). Two forms
/// name their own place in that RAM:
/// - header byte 2 = 3 and byte 1 not 20h, 30h or 35h: bytes 0-1 are the address in the
///   battery RAM's 64 KB and bytes 4-5 the length (the event log upload, command 25, comes back
///   in this form: D000, bank 3, 1000h);
/// - header byte 2 = 0 and byte 1 >= 80h: battery RAM 6048, length = bytes 4-5 - 168. This is
///   PNM's voice branding file: 6048 holds the table of the prompts the phone plays from its
///   battery RAM (78h and up), and the phone plays prompt 78h, the branding message, before
///   calls whose option says so (see `voice::branding_file`).
///
/// Anything else is a rate, speed dial, priority parsing, options or program file, or is
/// refused (1B).
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryFileInfo {
    /// Where the body goes: physical address 30000-3FFFF.
    pub physical: u32,
    /// The length the header gives; the phone takes exactly this many bytes.
    pub len: usize,
    /// The body's length once unpacked.
    pub body_len: usize,
    /// Reasons not to send it: the phone would refuse it, wait for more, or crash.
    pub problems: Vec<String>,
    /// What it would overwrite that the phone uses.
    pub warnings: Vec<String>,
    /// For a voice branding file (the 6048 form): the branding message it sets up.
    pub branding: Option<crate::voice::Branding>,
}

impl MemoryFileInfo {
    /// What the firmware keeps where this file starts, in plain words, or None for memory
    /// the firmware doesn't use for a known table.
    pub fn purpose(&self) -> Option<&'static str> {
        BATTERY_RAM_AREAS
            .iter()
            .find(|(from, to, _)| self.physical >= *from && self.physical < *to)
            .map(|(_, _, what)| *what)
    }

    pub fn summary(&self) -> String {
        if let Some(b) = &self.branding {
            return format!(
                "a voice branding file: {} bytes for the phone's battery RAM at {:05X}-{:05X}, with a branding \
                 message of {:.1} s (prompt 78h)",
                self.len,
                self.physical,
                self.physical + self.len.max(1) as u32 - 1,
                b.seconds()
            );
        }
        format!(
            "{} bytes for the phone's battery RAM at {:05X}-{:05X} (address {:04X} in its 64 KB{})",
            self.len,
            self.physical,
            self.physical + self.len.max(1) as u32 - 1,
            self.physical - 0x30000,
            match self.purpose() {
                Some(what) => format!(", where it keeps {what}"),
                None => String::new(),
            }
        )
    }
}

/// Areas of the battery RAM the phone uses, from the firmware (see the emulator's notes).
const BATTERY_RAM_AREAS: &[(u32, u32, &str)] = &[
    (0x30400, 0x30A0E, "the priority parsing (dialing patterns)"),
    (0x30A0E, 0x30D60, "the speed dials"),
    (0x31000, 0x32000, "the registers and options"),
    (
        0x32000,
        0x36000,
        "the rates (from 32000; how far depends on the rate file)",
    ),
    (
        0x36048,
        0x360C8,
        "the voice branding table (the prompts it plays from this memory, 78h and up)",
    ),
    (0x38000, 0x39000, "the program loader's area"),
    (0x3D000, 0x3E000, "the event log"),
];

/// Read a voice file (or any 168-byte-header file) and say where the phone would put it.
pub fn memory_file_info(file: &[u8]) -> Result<MemoryFileInfo, String> {
    if file.starts_with(b"RIFF") {
        return Err(
            "this is a sound recording (WAV): make a voice branding file from it first (the button below, or \
             --make-branding). The phone's standard prompts are on its voice EPROM (a 27C010 chip), which no \
             download changes"
                .into(),
        );
    }
    if file.len() == 0x10000 || file.len() == 0x20000 {
        return Err(format!(
            "this is {} KB, the size of a chip image (a voice ROM or program ROM dump). A voice ROM is a chip in the \
             phone (27C010) that no download can write: burn the image to a chip and fit it instead",
            file.len() / 1024
        ));
    }
    if file.len() < SPEED_BODY_START {
        return Err(format!(
            "{} bytes: too short for a PNM file (its header alone is {SPEED_BODY_START})",
            file.len()
        ));
    }
    let word = |i: usize| u16::from_le_bytes([file[i], file[i + 1]]) as usize;
    let (physical, len) = match (file[0], file[1], file[2]) {
        (0x06, _, _) => return Err("this is a rate file (header byte 0 = 06): send it with Download Rates".into()),
        (_, b1, 0) if b1 >= 0x80 => {
            let total = word(4);
            if total < SPEED_BODY_START {
                return Err(format!(
                    "its header gives a length of {total}, less than the 168-byte header itself"
                ));
            }
            (0x36048u32, total - SPEED_BODY_START)
        }
        (_, _, 2) => return Err("this is a program file (header byte 2 = 2): send it with Download Program".into()),
        (_, 0x20, 3) => return Err("this is a registers and options file (header bytes 1-2 = 20 03)".into()),
        (_, 0x30, 3) => return Err("this is a priority parsing file (header bytes 1-2 = 30 03)".into()),
        (_, 0x35, 3) => {
            return Err("this is a speed dial file (header bytes 1-2 = 35 03): send it with Download Speed Dial".into())
        }
        (_, _, 3) => (0x30000 + word(0) as u32, word(4)),
        (b0, b1, b2) => {
            return Err(format!(
                "the phone refuses a file whose header starts {b0:02X} {b1:02X} {b2:02X} (it answers 1B): a file it \
                 takes has byte 2 = 3 (bytes 0-1 its address in the battery RAM) or byte 2 = 0 with byte 1 >= 80"
            ))
        }
    };
    let body = unpack_body(&file[SPEED_BODY_START..]);
    let body_len = body.len();
    let mut problems = Vec::new();
    let mut warnings = Vec::new();
    let branding = if physical == crate::voice::BRAND_AT {
        crate::voice::branding_in(&body)
    } else {
        None
    };
    if let Some(b) = &branding {
        if !b.in_file {
            warnings.push(format!(
                "its branding message (prompt 78h) points outside the file, to {:05X}-{:05X}: the phone would \
                 play whatever is there",
                b.start,
                b.end().saturating_sub(1)
            ));
        } else if b.end() > crate::voice::BRAND_SAFE_END {
            warnings.push(format!(
                "its branding message runs past {:05X}: a program download spoils its end, and the phone then \
                 stops playing it until it is sent again",
                crate::voice::BRAND_SAFE_END
            ));
        }
    }
    if len == 0 {
        problems.push("its header gives a length of 0".into());
    }
    if body_len > len {
        problems.push(format!(
            "its body unpacks to {body_len} bytes, more than the {len} its header gives: the phone would refuse the end (19)"
        ));
    } else if body_len < len {
        problems.push(format!(
            "its body unpacks to {body_len} bytes, fewer than the {len} its header gives: the phone would wait for the rest"
        ));
    }
    let end = physical + len as u32;
    if end > 0x3E000 {
        problems.push(format!(
            "it would run to {:05X}, into 3E000-3FFFF, the memory the phone works in (E000-FFFF) while it takes the \
             file: the phone would crash",
            end - 1
        ));
    }
    for (from, to, what) in BATTERY_RAM_AREAS {
        // a branding file is meant for the branding table
        if physical < *to && end > *from && !(branding.is_some() && *from == crate::voice::BRAND_AT) {
            warnings.push(format!("it overwrites {what} ({from:05X}-{:05X})", to - 1));
        }
    }
    Ok(MemoryFileInfo {
        physical,
        len,
        body_len,
        problems,
        warnings,
        branding,
    })
}

/// The phone's start-up check of a downloaded program (2F6C): the "ELCOTEL," bytes at B6 sum
/// to 34h, and the word at 7FFE is the sum of the 16-bit words 0000-7FFD.
pub fn program_image_check(img: &[u8]) -> (bool, bool, String) {
    if img.len() < 0x8000 {
        return (false, false, String::new());
    }
    let sig = img[0xB6..0xBE].iter().fold(0u8, |a, b| a.wrapping_add(*b)) == 0x34;
    let sum = img[..0x7FFE]
        .chunks(2)
        .fold(0u16, |a, w| a.wrapping_add(u16::from_le_bytes([w[0], w[1]])));
    let sum_ok = u16::from_le_bytes([img[0x7FFE], img[0x7FFF]]) == sum;
    let text: String = img[0x98..0xA4]
        .iter()
        .map(|b| {
            if b.is_ascii_graphic() || *b == b' ' {
                *b as char
            } else {
                '.'
            }
        })
        .collect();
    (sig, sum_ok, text.trim().to_string())
}

/// What a program (firmware update, `.V94`) file holds, checked the way PNM and the phone
/// check it.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgramInfo {
    /// Bytes 8-9: LP (Series 5), KX (KX-5502), TP or BL. PNM refuses a file for another model.
    pub model_code: String,
    /// Bytes 10-15 as "05.04.04". The firmware refuses a major version other than its own.
    pub version: String,
    pub packed_len: usize,
    pub unpacked_len: usize,
    /// The version text inside the program ("PCM 05.02.00"), when the file has the layout of
    /// the stand-in loader's files (the first 256 bytes ride in front of the loader).
    pub program_text: Option<String>,
    /// The file carries the emulator's / ELCOMPILER's stand-in loader.
    pub stand_in_loader: bool,
    /// Reasons the phone would refuse or lose the download, found in the file.
    pub problems: Vec<String>,
    /// The file has the stand-in layout, so the app sends it in checked pieces with its own
    /// receiver (`RECEIVER`) and the file's loader isn't used.
    pub in_pieces: bool,
    /// Things that look odd but don't stop the download.
    pub warnings: Vec<String>,
}

/// Read a program file. A program file is a PNM file with a 168-byte header (PNM sends the
/// first 109 bytes): byte 2 = 2 marks a program, byte 5 must be 80h, bytes 8-9 the model code
/// and 10-15 the version digits; the packed body follows from byte 168. Its body unpacks to a
/// 4 KB first part carrying the file's loader (at 100h) and 7F00h program bytes.
pub fn program_info(file: &[u8]) -> Result<ProgramInfo, String> {
    if file.len() < SPEED_BODY_START {
        return Err(format!(
            "{} bytes: too short for a program file (its header alone is {SPEED_BODY_START})",
            file.len()
        ));
    }
    if file[0] == 0x06 {
        return Err("this is a rate file (header byte 0 = 06), not a program".into());
    }
    if file[2] != 2 || file[5] != 0x80 || file[1] >= 0x80 {
        return Err(format!(
            "not a program file: its header marks it as something else (bytes 1, 2, 5 = {:02X} {:02X} {:02X}; \
             a program has byte 2 = 02 and byte 5 = 80)",
            file[1], file[2], file[5]
        ));
    }
    let model_code: String = file[8..10].iter().map(|b| *b as char).collect();
    let digits = &file[10..16];
    if !digits.iter().all(|b| b.is_ascii_digit()) {
        return Err("header bytes 10-15 don't hold the version digits (for example 050404)".into());
    }
    let d: String = digits.iter().map(|b| *b as char).collect();
    let version = format!("{}.{}.{}", &d[0..2], &d[2..4], &d[4..6]);
    let packed = &file[SPEED_BODY_START..];
    let body = unpack_body(packed);
    let unpacked_len = body.len();
    let mut warnings = Vec::new();
    let mut problems = Vec::new();

    if !matches!(model_code.as_str(), "LP" | "KX" | "TP" | "BL") {
        warnings.push(format!(
            "model code \"{model_code}\" isn't one PNM knows (LP, KX, TP or BL); PNM would refuse it"
        ));
    }
    if &d[0..2] != "05" {
        problems.push(format!(
            "it is marked version {version}; the phone takes only major version 05 and answers 1B"
        ));
    }
    let want = PROGRAM_FIRST_PART + PROGRAM_SECOND_PART;
    if unpacked_len != want {
        problems.push(format!(
            "its body unpacks to {unpacked_len} bytes, not {want} (4 KB loader part + 7F00h program bytes); \
             the phone's count would run past the end or stop short (19)"
        ));
    }
    let loader = &body[0x100.min(unpacked_len)..0x180.min(unpacked_len)];
    let stand_in_loader = loader.starts_with(&STAND_IN_LOADER_START);
    // a file with the stand-in layout goes in checked pieces with the app's own receiver, so
    // its loader's flaws don't matter
    let in_pieces = stand_in_loader && unpacked_len == want;
    if loader.len() < 0x10 || loader[..0x10].iter().all(|b| *b == 0) {
        problems.push("there is no loader at 100h of the first part, where the phone jumps after every block".into());
    }
    if !in_pieces && loader.windows(OLD_LOADER_RESUME.len()).any(|w| w == OLD_LOADER_RESUME) {
        problems.push(
            "it carries the earlier stand-in loader (ELCOMPILER's), which goes on at A901: when a block ends just \
             as the phone's 1 KB staging buffer fills, the next block runs over and the end is refused (19)"
                .into(),
        );
    }
    if !in_pieces
        && unpacked_len > PROGRAM_FIRST_PART
        && body[PROGRAM_FIRST_PART - 1] == 0
        && body[PROGRAM_FIRST_PART] == 0
    {
        problems.push(
            "the 4 KB first part ends inside a run of zeros that goes on into the program: the phone stores one \
             zero twice there, the program lands a byte late and the end is refused (19)"
                .into(),
        );
    }
    let mut program_text = None;
    if in_pieces {
        // the stand-in layout: the program's first 256 bytes ride at the start of the first part
        let mut img = body[..0x100].to_vec();
        img.extend_from_slice(&body[PROGRAM_FIRST_PART..]);
        let (sig, sum, text) = program_image_check(&img);
        if !sig || !sum {
            problems.push(format!(
                "the program \"{text}\" would fail the phone's start-up check ({}), so the phone would raise alarm 14 \
                 and keep running from its EPROM",
                match (sig, sum) {
                    (false, false) => "no ELCOTEL, mark and a wrong checksum",
                    (false, true) => "no ELCOTEL, mark",
                    _ => "wrong checksum",
                }
            ));
        }
        if !text.starts_with("PCM 05") {
            warnings.push(format!("the program's version text reads \"{text}\", not PCM 05.xx.xx"));
        }
        if img.windows(ELCOMPILER_START.len()).any(|w| w == ELCOMPILER_START) {
            warnings.push(
                "this program was made with ELCOMPILER and doesn't answer calls: once it runs, the phone can't be \
                 reached from here (a real phone's line stayed busy) until someone holds the program button while \
                 the phone starts, which brings back its own program"
                    .into(),
            );
        }
        program_text = Some(text);
    }
    Ok(ProgramInfo {
        model_code,
        version,
        packed_len: packed.len(),
        unpacked_len,
        program_text,
        stand_in_loader,
        problems,
        in_pieces,
        warnings,
    })
}

/// The 32 KB program a stand-in layout file carries: its first 256 bytes ride at the start of
/// the 4 KB first part, the rest is the second part. It goes to the phone's program memory at
/// 20000-27FFF.
pub fn program_image(file: &[u8]) -> Option<Vec<u8>> {
    let body = unpack_body(&file[SPEED_BODY_START.min(file.len())..]);
    if body.len() != PROGRAM_FIRST_PART + PROGRAM_SECOND_PART {
        return None;
    }
    let mut img = body[..0x100].to_vec();
    img.extend_from_slice(&body[PROGRAM_FIRST_PART..]);
    Some(img)
}

/// The first (and only) block of a download in pieces: a first part holding just `RECEIVER`
/// at 100h, ended with FFh, and one byte of the second part that isn't zero, so the phone runs
/// the receiver at the end of this block (and the block doesn't end the file: no 00 00).
pub fn receiver_block() -> Vec<u8> {
    let mut part = vec![0u8; PROGRAM_FIRST_PART];
    part[0x100..0x100 + RECEIVER.len()].copy_from_slice(&RECEIVER);
    part[PROGRAM_FIRST_PART - 1] = 0xFF;
    part.push(0x01);
    pack_body(&part)
}

/// CRC-16 as the receiver figures it (CCITT polynomial 1021h, starting at FFFFh).
pub fn crc16(data: &[u8]) -> u16 {
    let mut c = 0xFFFFu16;
    for &b in data {
        c ^= (b as u16) << 8;
        for _ in 0..8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 };
        }
    }
    c
}

/// A packet for the receiver: the data, then its CRC (high byte first).
pub fn piece_packet(data: &[u8]) -> Vec<u8> {
    let mut p = data.to_vec();
    p.extend_from_slice(&crc16(data).to_be_bytes());
    p
}

/// Pack the start of `raw` with zero runs (`00 n`) into at most `max` bytes; returns the
/// packed bytes and how many bytes of `raw` they hold.
pub fn pack_some(raw: &[u8], max: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == 0 {
            if out.len() + 2 > max {
                break;
            }
            let n = raw[i..].iter().take(255).take_while(|b| **b == 0).count();
            out.extend_from_slice(&[0, n as u8]);
            i += n;
        } else {
            if out.len() + 1 > max {
                break;
            }
            out.push(raw[i]);
            i += 1;
        }
    }
    (out, i)
}

/// The areas of the program memory the app checks and writes in turn: 100h-FFFh, then 4 KB at
/// a time, and the first 256 bytes (with the ELCOTEL mark the phone looks for) last, so a
/// download cut short never leaves a program that looks whole. None crosses an 8 KB window.
pub const PIECE_AREAS: [(usize, usize); 9] = [
    (0x100, 0x1000),
    (0x1000, 0x2000),
    (0x2000, 0x3000),
    (0x3000, 0x4000),
    (0x4000, 0x5000),
    (0x5000, 0x6000),
    (0x6000, 0x7000),
    (0x7000, 0x8000),
    (0x0000, 0x0100),
];

/// The most data bytes in one packet for the receiver (its buffer holds 512).
pub const PIECE_MAX: usize = 256;

/// About how long sending a program in pieces takes at `bits_per_second`: the header, the
/// receiver's block, the program packed (with 7 bytes and a short wait for each packet), and
/// two area checks for each area.
pub fn pieces_seconds(img: &[u8], bits_per_second: u32) -> u64 {
    let packed = pack_body(img).len();
    let packets = packed.div_ceil(PIECE_MAX / 2) + 2 * PIECE_AREAS.len();
    let bytes = SPEED_HEADER_LEN + receiver_block().len() + 20 + packed + packets * 10;
    let bps = bits_per_second.max(300) as u64;
    bytes as u64 * 10 / bps + packets as u64 / 3 + 5
}

/// How "Download Program" sends a file, in a few words, and about how long it takes at 1200
/// bit/s (the most the phone's modem does).
pub fn program_download_plan(file: &[u8]) -> (String, u64) {
    match program_image(file).filter(|_| program_info(file).map(|i| i.in_pieces).unwrap_or(false)) {
        Some(img) => (
            "in small checked pieces (only a damaged piece is sent again)".into(),
            pieces_seconds(&img, 1200),
        ),
        None => {
            let blocks = packed_blocks(&file[SPEED_BODY_START.min(file.len())..]);
            (
                format!("as a 109-byte header and {} blocks", blocks.len()),
                download_seconds(SPEED_HEADER_LEN, &blocks, 1200),
            )
        }
    }
}

/// About how long a file download takes: every byte travels as 10 bits (8N1), plus the
/// command and frame bytes around each block and the phone's work after each block (copying
/// it out, running the file's loader). A full program file took about nine minutes in the
/// Elcotel emulator.
pub fn download_seconds(header_len: usize, blocks: &[Vec<u8>], bits_per_second: u32) -> u64 {
    let bytes: usize = header_len + 6 + blocks.iter().map(|b| b.len() + 7).sum::<usize>();
    let bps = bits_per_second.max(300) as u64;
    bytes as u64 * 10 / bps + blocks.len() as u64 * 6
}

/// The model code a phone's program file must carry.
pub fn program_model_code(model: &str) -> Option<&'static str> {
    if model.starts_with("KX") {
        Some("KX")
    } else if model.starts_with("Series 5") || model.starts_with("R94") {
        Some("LP")
    } else {
        None
    }
}

/// The 109-byte header frame data PNM sends for a program (CommCtlMfunnSendHdr): byte 16 is
/// kept, and for a phone running 05.01.07 to 05.02.02 the phone's own version digits go into
/// bytes 10-15.
pub fn program_header(file: &[u8], phone_version: &str) -> Vec<u8> {
    let mut h = file[..SPEED_HEADER_LEN.min(file.len())].to_vec();
    h.resize(SPEED_HEADER_LEN, 0);
    let v = phone_version.trim();
    if v.len() == 8 && v > "05.01.06" && v < "05.02.03" {
        let d: Vec<u8> = v.bytes().filter(|b| b.is_ascii_digit()).collect();
        if d.len() == 6 {
            h[10..16].copy_from_slice(&d);
        }
    }
    h
}

/// Undo the zero-run packing of a file body (what the firmware's loader does).
pub fn unpack_body(packed: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0;
    while i < packed.len() {
        if packed[i] == 0 {
            let n = packed.get(i + 1).copied().unwrap_or(0) as usize;
            if n == 0 {
                break; // 00 00 ends the data
            }
            v.resize(v.len() + n, 0);
            i += 2;
        } else {
            v.push(packed[i]);
            i += 1;
        }
    }
    v
}

/// The speed dials in a speed-dial file (code, number), for the entries in use.
pub fn read_speed_dial_file(file: &[u8]) -> Vec<(u32, String)> {
    let body = unpack_body(&file[SPEED_BODY_START.min(file.len())..]);
    body.chunks(17)
        .zip(SPEED_CODES)
        .filter_map(|(e, code)| {
            let n = (*e.first()? as usize)
                .min(SPEED_MAX_DIGITS)
                .min(e.len().saturating_sub(1));
            if n == 0 {
                return None;
            }
            let s: String = e[1..=n]
                .iter()
                .map(|d| match d {
                    0..=9 => (b'0' + d) as char,
                    11 => '*',
                    12 => '#',
                    _ => '?',
                })
                .collect();
            Some((code, s))
        })
        .collect()
}

/// Logon message: the station id's digits as byte values (a 10-digit id is packed as PNM does).
pub fn logon_message(station_id: &str) -> Vec<u8> {
    let mut id: String = station_id.chars().filter(|c| c.is_ascii_digit()).collect();
    while id.len() < 4 {
        id.insert(0, '0');
    }
    let mut v = vec![STX];
    let digits: Vec<u8> = id.bytes().map(|c| c - b'0').collect();
    if digits.len() == 10 {
        for p in digits.chunks(2) {
            let hi = if v.len() == 1 {
                (p[0].wrapping_sub(2)) * 16 + 128
            } else {
                p[0] * 16
            };
            v.push(hi.wrapping_add(p[1]));
        }
    } else {
        v.extend(digits);
    }
    v.push(ETX);
    v
}

/// The password frame (CommCtlMfunbLogon2Fon). `flags` is the byte after the ANI
/// (`LOGON_SET_CLOCK` has the phone set its clock to `now`; PNM always sends it).
pub fn password_frame(ani: &str, password: &str, now: chrono::NaiveDateTime, flags: u8) -> Vec<u8> {
    let digits: Vec<u8> = ani
        .chars()
        .filter(|c| c.is_ascii_digit())
        .map(|c| c as u8 - b'0')
        .collect();
    let mut d: Vec<u8> = if digits.len() >= 7 {
        digits[digits.len() - 7..].to_vec()
    } else {
        let mut v = vec![0; 7 - digits.len()];
        v.extend(digits);
        v
    };
    d.push(flags);
    d.extend_from_slice(&clock_bytes(now));
    let pwd: Vec<u8> = password.bytes().take(8).collect();
    d.push(enc(pwd.len() as u8));
    let mut s = pwd.len() as u32;
    for i in 0..8 {
        let c = pwd.get(i).copied().unwrap_or(0);
        s += c as u32;
        d.push(enc(c));
    }
    d.push(enc((s % 256) as u8));
    frame(&d)
}

/// Split a .R94 rate file's packed body into download blocks (CommCtlMfunnSendAFile).
pub const RATE_BODY_START: usize = 268;
pub fn rate_blocks(file: &[u8]) -> Vec<Vec<u8>> {
    packed_blocks(&file[RATE_BODY_START.min(file.len())..])
}

/// Blocks of up to 1024 bytes, never ending a block on the first byte of a `00 n` pair,
/// the last one terminated with 00 00.
pub fn packed_blocks(body: &[u8]) -> Vec<Vec<u8>> {
    let mut blocks = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    for &b in body {
        if cur.len() == 1024 || (cur.len() == 1023 && b == 0) {
            blocks.push(std::mem::take(&mut cur));
        }
        cur.push(b);
    }
    cur.push(0);
    cur.push(0);
    blocks.push(cur);
    blocks
}

// ------------------------------------------------------------------ decoding replies

pub fn decode_versions(d: &[u8]) -> Versions {
    let num = |s: &[u8]| s.iter().map(|b| format!("{b:02}")).collect::<Vec<_>>().join(".");
    let letter = |b: Option<&u8>| {
        b.filter(|b| **b != 0 && b.is_ascii_graphic())
            .map(|b| (*b as char).to_string())
            .unwrap_or_default()
    };
    let mut v = Versions::default();
    if d.len() >= 3 {
        v.program = num(&d[0..3]) + &letter(d.get(8));
    }
    if d.len() >= 8 {
        v.serial = d[3..8].iter().map(|b| format!("{}{}", b >> 4, b & 15)).collect();
    }
    if d.len() >= 12 {
        v.chip = num(&d[9..12]) + &letter(d.get(12));
    }
    if d.len() >= 15 {
        v.model_code = format!("{:02}{:02}", d[13], d[14]);
    }
    v
}

pub fn decode_status(d: &[u8]) -> Option<PhoneStatus> {
    if d.len() < 48 {
        return None;
    }
    let u16le = |i: usize| d[i] as u32 | (d[i + 1] as u32) << 8;
    let u32le = |i: usize| d[i] as u64 | (d[i + 1] as u64) << 8 | (d[i + 2] as u64) << 16 | (d[i + 3] as u64) << 24;
    Some(PhoneStatus {
        cashbox: u16le(0) as f64 * 0.05,
        last_collected: u16le(2) as f64 * 0.05,
        alarms: (0..32u8).filter(|k| d[4 + *k as usize] != 0).collect(),
        clock: clock_text(&d[36..42]),
        totalizer: u32le(44) as f64 * 0.05,
        totalizer_raw: u32le(44) as u32,
    })
}

pub fn decode_counters(d: &[u8]) -> Option<Vec<u32>> {
    if d.len() < 202 {
        return None;
    }
    Some((0..101).map(|i| d[2 * i] as u32 | (d[2 * i + 1] as u32) << 8).collect())
}

/// PNM's call-count categories (sub2033), from the 101 counters (1-based call types).
/// PNM's name for a call type: the same groups it sums the call counters into (the counters are
/// kept per call type), plus type 21, "Call Home (Alr/SMDR)". Used to name call records (SMDR).
pub fn call_type_name(t: u8) -> &'static str {
    match t {
        5 | 20 => "Local Coin",
        6..=9 => "Other Coin",
        41..=56 | 72..=75 => "Zero Plus",
        34 | 37 | 38 => "Zero Minus",
        10 | 11 | 14 => "Dial Around",
        100 => "Debit Card",
        99 => "Dataport",
        21 => "Call Home",
        _ => "Other",
    }
}

/// The numbers the stock firmware recognizes as carrier access numbers (tables at 434E-436E).
pub const CARRIER_ACCESS_NUMBERS: [&str; 3] = ["18008778000", "18008888000", "9501002"];

/// The name for a call record: its call type's group, or Dial Around when the type isn't one of
/// PNM's groups but the number dialled is a carrier access number.
pub fn record_type_name(t: u8, dialed: &str) -> &'static str {
    let name = call_type_name(t);
    let digits: String = dialed.chars().filter(|c| c.is_ascii_digit()).collect();
    if name == "Other" && CARRIER_ACCESS_NUMBERS.iter().any(|n| digits.starts_with(n)) {
        "Dial Around"
    } else {
        name
    }
}

pub fn counter_categories(c: &[u32]) -> [u32; 8] {
    let g = |i: usize| c.get(i - 1).copied().unwrap_or(0);
    let total: u32 = c.iter().sum();
    let local = g(5) + g(20);
    let other_coin = g(6) + g(7) + g(8) + g(9);
    let zero_plus = (41..=56).map(g).sum::<u32>() + g(72) + g(73) + g(74) + g(75);
    let zero_minus = g(34) + g(37) + g(38);
    let dial_around = g(10) + g(11) + g(14);
    let debit = g(100);
    let dataport = g(99);
    let other = total.saturating_sub(local + other_coin + zero_plus + zero_minus + dial_around + debit + dataport);
    [
        local,
        other_coin,
        zero_plus,
        zero_minus,
        dial_around,
        debit,
        dataport,
        other,
    ]
}

fn digits_of(b: u8) -> String {
    let mut s = String::new();
    for n in [b >> 4, b & 15] {
        match n {
            0..=9 => s.push((b'0' + n) as char),
            11 => s.push('*'),
            12 => s.push('#'),
            _ => {}
        }
    }
    s
}

pub fn decode_smdr(data: &[u8]) -> Vec<SmdrRecord> {
    data.chunks(64)
        .filter(|r| r.len() == 64)
        .map(|r| {
            let y = unbcd(r[46]);
            let year = if y > 35 { 1900 + y } else { 2000 + y };
            SmdrRecord {
                dialed: r[12..20].iter().map(|b| digits_of(*b)).collect(),
                date: format!(
                    "{year:04}-{:02}-{:02} {:02}:{:02}",
                    unbcd(r[20]),
                    unbcd(r[21]),
                    unbcd(r[22]),
                    unbcd(r[23])
                ),
                duration_secs: r[25] as u32 | (r[26] as u32) << 8,
                price: r[27] as u32 | (r[28] as u32) << 8,
                call_type: r[29],
            }
        })
        .collect()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" ")
}

// ------------------------------------------------------------------ the call

#[derive(Debug)]
enum Fail {
    Cancelled,
    Lost,
    Io(String),
    Timeout(&'static str),
    /// A reply came, but garbled (its sum is wrong, or it stopped partway).
    Damaged(&'static str),
    /// Data reached the phone damaged, and the phone went silent.
    SentDamaged(&'static str),
    /// The call didn't get through; `true` when trying again can help.
    NoConnect(String, bool),
    Refused(String),
}

impl Fail {
    /// The line let us down, rather than the phone or the settings saying no.
    fn worth_redialing(&self) -> bool {
        match self {
            Fail::Lost | Fail::Timeout(_) | Fail::Damaged(_) | Fail::SentDamaged(_) => true,
            Fail::NoConnect(_, again) => *again,
            Fail::Cancelled | Fail::Io(_) | Fail::Refused(_) => false,
        }
    }

    /// The phone's line was busy (it's still holding an earlier call, or someone is on it).
    fn busy(&self) -> bool {
        matches!(self, Fail::NoConnect(w, _) if w.starts_with("BUSY") || w.contains("the line is busy"))
    }

    /// The least wait before dialing again. The phone holds the line for 30 s after data
    /// reaches it damaged, so dialing sooner only finds it busy.
    fn redial_after(&self) -> u64 {
        match self {
            Fail::SentDamaged(_) | Fail::Damaged(_) => 35,
            f if f.busy() => 30,
            _ => 0,
        }
    }
}

/// Why a call through the built-in SIP modem failed, in plain words, from its "SIP: ..." lines;
/// and whether dialing again can help.
pub fn sip_reason(text: &str) -> Option<(String, bool)> {
    for line in text.lines().rev() {
        let Some(l) = line.trim().strip_prefix("SIP: ") else {
            continue;
        };
        if let Some(rest) = l.strip_prefix("call failed: ") {
            let rest = rest.split(" (sip:").next().unwrap_or(rest).trim();
            let code: u16 = rest.split_whitespace().next().and_then(|c| c.parse().ok()).unwrap_or(0);
            return Some(match code {
                401 | 403 | 407 => (
                    format!("the SIP provider refused the account or the call ({rest}); check the SIP user name and password"),
                    false,
                ),
                404 | 410 | 484 | 604 => (format!("the number isn't in service or is mistyped ({rest})"), false),
                486 | 600 => (format!("the line is busy ({rest})"), true),
                // a SIP request goes unanswered for 32 s before the sender gives up on it
                _ if rest.split(" after ").nth(1).and_then(|s| s.trim_end_matches(" s").parse().ok()).unwrap_or(0) >= 30 => (
                    format!(
                        "the SIP provider got no reply from the phone's line ({rest}); the line or the adapter \
                         the phone is plugged into may be offline"
                    ),
                    true,
                ),
                _ => (format!("the SIP provider couldn't get through to the phone's line ({rest})"), true),
            });
        }
        if l.starts_with("no reply from the SIP server") || l.starts_with("no answer within") {
            return Some((l.to_string(), true));
        }
        if l == "the other end hung up" {
            return Some((
                "the line answered, then hung up before the modems connected".into(),
                true,
            ));
        }
        if let Some(m) = l.strip_prefix("modem: ") {
            if m.contains("no modem answered") {
                return Some(("something answered, but not the phone's modem".into(), true));
            }
            if m.contains("did not take") || m.contains("went away") {
                return Some((m.to_string(), true));
            }
        }
    }
    None
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Cancelled => write!(f, "Process canceled by user"),
            Fail::Lost => write!(f, "Lost carrier"),
            Fail::Io(e) => write!(f, "{e}"),
            Fail::Timeout(w) => write!(f, "No response to {w}"),
            Fail::Damaged(w) => write!(f, "The reply to {w} kept arriving damaged (a bad line)"),
            Fail::SentDamaged(w) => {
                let mut c = w.chars();
                let first = c.next().map(|c| c.to_ascii_uppercase()).unwrap_or_default();
                write!(f, "{first}{} reached the phone damaged (a bad line)", c.as_str())
            }
            Fail::NoConnect(w, _) => write!(f, "{w}"),
            Fail::Refused(w) => write!(f, "{w}"),
        }
    }
}

pub struct Session<'a> {
    wire: Box<dyn Wire + 'a>,
    buf: Vec<u8>,
    tx: Option<Sender<LinkEvent>>,
    cancel: Arc<AtomicBool>,
    pub log: Vec<String>,
    t0: Instant,
    data_mode: bool,
    /// What the modem said since dialing (for the reason a call failed).
    modem_text: String,
    /// Bytes a second the line carries, from the modem's CONNECT line.
    bytes_per_sec: f64,
}

/// How long after a frame's last byte the phone's answer may take. Whole frames are answered
/// within about 1.5 s on the real line; after a damaged one the phone says nothing.
const FRAME_ANSWER: f64 = 3.0;
/// The same for a block of a file, which the phone unpacks and puts in place before it
/// answers. (It gives up itself after 30.)
const BLOCK_ANSWER: f64 = 12.0;
/// The same for the password message. The phone checks it and sets its clock before it answers:
/// up to 3.15 s after the message on the real phone (most often 2.6-2.8 s), so the usual 3 s
/// gave up on whole messages. 8 s leaves room without delaying the redial much.
const PASSWORD_ANSWER: f64 = 8.0;
impl<'a> Session<'a> {
    pub fn new(wire: Box<dyn Wire + 'a>, tx: Option<Sender<LinkEvent>>, cancel: Arc<AtomicBool>) -> Self {
        Session {
            wire,
            buf: Vec::new(),
            tx,
            cancel,
            log: Vec::new(),
            t0: Instant::now(),
            data_mode: false,
            modem_text: String::new(),
            bytes_per_sec: 120.0,
        }
    }

    fn note(&mut self, s: impl Into<String>) {
        let line = format!("{:7.2}s  {}", self.t0.elapsed().as_secs_f64(), s.into());
        if let Some(tx) = &self.tx {
            let _ = tx.send(LinkEvent::Log(line.clone()));
        }
        self.log.push(line);
    }

    fn status(&self, s: &str) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(LinkEvent::Status(s.to_string()));
        }
    }

    fn check(&self) -> Result<(), Fail> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(Fail::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Send without showing the bytes (the password message): the log is kept on disk.
    fn send_hidden(&mut self, bytes: &[u8], shown: &str) -> Result<(), Fail> {
        self.check()?;
        self.note(format!("PC -> phone: {shown}"));
        self.wire.send(bytes).map_err(|e| Fail::Io(e.to_string()))
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), Fail> {
        self.check()?;
        let shown = if self.data_mode {
            format!(
                "PC -> phone: {}{}",
                hex(&bytes[..bytes.len().min(24)]),
                if bytes.len() > 24 {
                    format!(" ... ({} bytes)", bytes.len())
                } else {
                    String::new()
                }
            )
        } else {
            format!("PC -> modem: {}", String::from_utf8_lossy(bytes).trim())
        };
        self.note(shown);
        self.wire.send(bytes).map_err(|e| Fail::Io(e.to_string()))
    }

    fn pull(&mut self, wait: Duration) -> Result<usize, Fail> {
        self.check()?;
        let got = self.wire.recv(wait).map_err(|e| Fail::Io(e.to_string()))?;
        if !got.is_empty() {
            // the modem's own lines (the built-in one says why a call ended, and what it lost)
            let modem_says = contains(&got, b"SIP: ") || contains(&got, b"NO CARRIER");
            let shown = if self.data_mode && !modem_says {
                format!(
                    "phone -> PC: {}",
                    hex(&got[..got.len().min(32)])
                        + &if got.len() > 32 {
                            format!(" ... ({} bytes)", got.len())
                        } else {
                            String::new()
                        }
                )
            } else {
                let text: String = String::from_utf8_lossy(&got)
                    .chars()
                    .filter(|c| !c.is_control() || matches!(c, '\r' | '\n'))
                    .collect();
                self.modem_text.push_str(&text);
                format!("modem -> PC: {}", text.replace(['\r', '\n'], " ").trim())
            };
            self.note(shown);
            self.buf.extend_from_slice(&got);
            if self.data_mode && contains(&self.buf, b"NO CARRIER") {
                return Err(Fail::Lost);
            }
        }
        Ok(got.len())
    }

    /// Wait for one of the modem's result words; returns the line that matched.
    fn wait_result(&mut self, words: &[&str], secs: f64) -> Result<String, Fail> {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        loop {
            let text = String::from_utf8_lossy(&self.buf).to_string();
            for line in text.split(['\r', '\n']) {
                let l = line.trim();
                if let Some(w) = words.iter().find(|w| l == **w || l.starts_with(&format!("{} ", w))) {
                    let _ = w;
                    let found = l.to_string();
                    // drop everything up to and including that line
                    if let Some(p) = text.find(line) {
                        let cut = (p + line.len()).min(self.buf.len());
                        self.buf.drain(..cut);
                    } else {
                        self.buf.clear();
                    }
                    return Ok(found);
                }
            }
            if Instant::now() >= end {
                return Err(Fail::Timeout("the modem"));
            }
            self.pull(Duration::from_millis(100))?;
        }
    }

    /// Wait for one of `bytes` from the phone; returns it (bytes before it are dropped).
    fn wait_byte(&mut self, bytes: &[u8], secs: f64, what: &'static str) -> Result<u8, Fail> {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        loop {
            if let Some(p) = self.buf.iter().position(|b| bytes.contains(b)) {
                let b = self.buf[p];
                self.buf.drain(..=p);
                return Ok(b);
            }
            if Instant::now() >= end {
                return Err(Fail::Timeout(what));
            }
            self.pull(Duration::from_millis(100))?;
        }
    }

    fn need(&mut self, n: usize, secs: f64, what: &'static str) -> Result<(), Fail> {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        while self.buf.len() < n {
            if Instant::now() >= end {
                return Err(Fail::Timeout(what));
            }
            self.pull(Duration::from_millis(100))?;
        }
        Ok(())
    }

    /// Like `need`, but also gives up when the phone stops sending partway: at 300 bit/s or
    /// more, bytes of one reply are never seconds apart.
    fn need_flowing(&mut self, n: usize) -> bool {
        let mut last = Instant::now();
        while self.buf.len() < n {
            match self.pull(Duration::from_millis(100)) {
                Ok(0) if last.elapsed() > Duration::from_millis(1800) => return false,
                Ok(0) => {}
                Ok(_) => last = Instant::now(),
                Err(_) => return false,
            }
        }
        true
    }

    /// Wait until the phone has stopped sending, and forget what came.
    fn quiet(&mut self) -> Result<(), Fail> {
        let end = Instant::now() + Duration::from_secs(8);
        let mut last = Instant::now();
        while last.elapsed() < Duration::from_millis(700) && Instant::now() < end {
            if self.pull(Duration::from_millis(100))? > 0 {
                last = Instant::now();
            }
        }
        self.buf.clear();
        Ok(())
    }

    /// Ask, and ask again (three times in all) when the reply is missing or damaged. Only for
    /// requests that change nothing in the phone.
    fn query(&mut self, cmd: u8, what: &'static str) -> Result<Result<Vec<u8>, u8>, Fail> {
        let mut tries = 1;
        loop {
            match self.query_once(cmd, what) {
                Err(e @ (Fail::Damaged(_) | Fail::Timeout(_))) => {
                    if tries >= 3 {
                        return Err(e);
                    }
                    tries += 1;
                    self.note(format!(
                        "{}: asking again (try {tries} of 3)",
                        match e {
                            Fail::Damaged(_) => "the reply arrived damaged",
                            _ => "no reply",
                        }
                    ));
                    self.quiet()?;
                }
                // 15: the command itself arrived garbled
                Ok(Err(NAK)) if tries < 3 => {
                    tries += 1;
                    self.note(format!(
                        "the phone didn't get {what}, sending it again (try {tries} of 3)"
                    ));
                    self.quiet()?;
                }
                r => return r,
            }
        }
    }

    /// Send 02 cmd 03 and read the framed reply: 06 <len lo> <len hi> <data> <sum>.
    /// Ok(Err(code)) when the phone answers with another single byte (for example "no more").
    fn query_once(&mut self, cmd: u8, what: &'static str) -> Result<Result<Vec<u8>, u8>, Fail> {
        self.buf.clear();
        self.send(&[STX, cmd, ETX])?;
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            self.need(
                1,
                end.saturating_duration_since(Instant::now()).as_secs_f64().max(0.1),
                what,
            )?;
            let first = self.buf[0];
            if first != ACK {
                self.buf.remove(0);
                if [NAK, 0x04, NOT_STORED, NOTHING, UNKNOWN_CMD, 0x19].contains(&first) {
                    if first == UNKNOWN_CMD {
                        self.note(format!("the phone doesn't know command {cmd:02X} ({what})"));
                    }
                    return Ok(Err(first));
                }
                continue; // line noise
            }
            if !self.need_flowing(3) {
                self.check()?;
                return Err(Fail::Damaged(what));
            }
            let len = self.buf[1] as usize | (self.buf[2] as usize) << 8;
            if len == 0 {
                self.buf.drain(..3);
                // a bare 06 00 00 (+ sum) means "nothing"
                let _ = self.need(1, 0.5, what);
                if !self.buf.is_empty() {
                    self.buf.remove(0);
                }
                return Ok(Ok(Vec::new()));
            }
            if !self.need_flowing(3 + len + 1) {
                self.check()?;
                if contains(&self.buf, b"NO CARRIER") {
                    return Err(Fail::Lost);
                }
                self.note(format!(
                    "{what}: {} of {} bytes arrived",
                    self.buf.len().saturating_sub(3),
                    len + 1
                ));
                return Err(Fail::Damaged(what));
            }
            let data = self.buf[3..3 + len].to_vec();
            let sum = self.buf[3 + len];
            self.buf.drain(..3 + len + 1);
            let want = (data.iter().map(|b| *b as u32).sum::<u32>() % 256) as u8;
            if sum != want {
                self.note(format!(
                    "checksum mismatch on {what} (got {sum:02X}, expected {want:02X})"
                ));
                return Err(Fail::Damaged(what));
            }
            return Ok(Ok(data));
        }
    }

    /// Send a command that the phone acknowledges with 06. PNM sends it up to four times when
    /// the answer is missing or says the command arrived garbled.
    fn command_ack(&mut self, cmd: u8, what: &'static str) -> Result<(), Fail> {
        for attempt in 1..=3 {
            self.buf.clear();
            self.send(&[STX, cmd, ETX])?;
            match self.wait_byte(&[ACK, NAK, UNKNOWN_CMD], 6.0, what) {
                Ok(ACK) => return Ok(()),
                // on a bad line the command itself may have arrived garbled: ask once more
                Ok(UNKNOWN_CMD) if attempt == 1 => {
                    self.note(format!("the phone says it doesn't know {what}; sending it again"));
                    self.quiet()?;
                }
                Ok(UNKNOWN_CMD) => {
                    return Err(Fail::Refused(format!("The phone doesn't know {what} ({cmd:02X})")));
                }
                Ok(_) | Err(Fail::Timeout(_)) if attempt < 3 => {
                    self.note(format!("{what} wasn't acknowledged, sending it again"));
                    self.quiet()?;
                }
                Ok(_) => break,
                Err(e) => return Err(e),
            }
        }
        Err(Fail::Refused(format!("Phone rejected {what}")))
    }

    fn data_ack(&mut self, data: &[u8], what: &'static str) -> Result<bool, Fail> {
        self.buf.clear();
        self.send(data)?;
        Ok(self.frame_answer(data, &[ACK, NAK], FRAME_ANSWER, what)? == ACK)
    }

    /// The phone's answer to frame `f`, just sent. When a frame arrives damaged (a wrong sum,
    /// or a byte too many or too few) the firmware (AB78-ABE5) says nothing: it stays waiting,
    /// takes no more commands, and hangs up 30 seconds later. So silence ends the call here,
    /// and dialing again is the way on. `patience` is how long a whole frame's answer may take.
    fn frame_answer(&mut self, f: &[u8], answers: &[u8], patience: f64, what: &'static str) -> Result<u8, Fail> {
        let end = Instant::now() + Duration::from_secs_f64(f.len() as f64 / self.bytes_per_sec + patience);
        while Instant::now() < end {
            self.pull(Duration::from_millis(100))?;
            if let Some(&b) = self.buf.first() {
                // the answer is one byte; more is the noise of the phone hanging up, and an
                // answer mustn't be read into it
                let settle = Instant::now() + Duration::from_millis(150);
                while Instant::now() < settle {
                    self.pull(Duration::from_millis(50))?;
                }
                if answers.contains(&b) && self.buf.len() == 1 {
                    self.buf.clear();
                    return Ok(b);
                }
                break;
            }
        }
        self.note(format!(
            "no answer: {what} reached the phone damaged. It doesn't say so, and takes nothing more in this call"
        ));
        Err(Fail::SentDamaged(what))
    }
    /// A command followed by a frame of data, as PNM writes the totalizer and the cashbox: both
    /// go again while the phone says the data arrived damaged.
    fn write_value(&mut self, cmd: u8, data: &[u8], what: &'static str) -> Result<(), Fail> {
        for _ in 0..3 {
            self.command_ack(cmd, what)?;
            if self.data_ack(&frame(data), what)? {
                return Ok(());
            }
            self.note(format!("{what}: the data arrived damaged, sending it again"));
            self.quiet()?;
        }
        Err(Fail::Refused(format!("Phone rejected {what}")))
    }

    /// The phone's status. Command 20 also has the phone mark its alarms as reported and zero
    /// them, so a reply damaged on the way would lose them. Read it with A0 first, which
    /// changes nothing and can be asked again; once it is safe here, 20 tells the phone so.
    fn read_status(&mut self, cmd: u8, peek: Option<u8>) -> Result<Option<PhoneStatus>, Fail> {
        if let Some(p) = peek.filter(|p| *p != cmd) {
            if let Ok(d) = self.query(p, "the status request")? {
                if let Some(s) = decode_status(&d) {
                    if !s.alarms.is_empty() || s.last_collected > 0.0 {
                        self.note("status received; telling the phone its alarms were reported");
                        match self.query_once(cmd, "the status request") {
                            Err(e @ (Fail::Lost | Fail::Cancelled | Fail::Io(_))) => return Err(e),
                            Err(_) => self.quiet()?,
                            Ok(_) => {}
                        }
                    }
                    return Ok(Some(s));
                }
            }
        }
        match self.query(cmd, "the status request")? {
            Ok(d) => {
                let s = decode_status(&d);
                if s.is_none() {
                    self.note(format!("status reply too short ({} bytes)", d.len()));
                }
                Ok(s)
            }
            Err(_) => Ok(None),
        }
    }

    /// The call records. The phone moves on with every block it sends, so a damaged block can't
    /// be asked for by itself: start again from the header. It erases the records only after
    /// answering "no more".
    fn read_smdr(&mut self, header: u8, block: u8) -> Result<Vec<u8>, Fail> {
        let mut kept: Vec<u8> = Vec::new();
        let mut tries = 1;
        loop {
            let mut all: Vec<u8> = Vec::new();
            let failed = (|| -> Result<(), Fail> {
                if let Err(code) = self.query(header, "the SMDR request")? {
                    if kept.is_empty() {
                        self.note(format!(
                            "No SMDR to transmit (reply {code:02X}). The phone keeps call records only once \
                             its recording builds them up; with factory options it may never have any."
                        ));
                    }
                    // the "no more" got lost on the way: what came before it was everything
                    all = std::mem::take(&mut kept);
                    return Ok(());
                }
                for _ in 0..400 {
                    match self.query_once(block, "an SMDR block")? {
                        Ok(d) if !d.is_empty() => all.extend(d),
                        _ => break,
                    }
                }
                Ok(())
            })();
            match failed {
                Ok(()) => return Ok(all),
                Err(e @ (Fail::Damaged(_) | Fail::Timeout(_))) => {
                    if tries >= 3 {
                        return Err(e);
                    }
                    tries += 1;
                    self.note(format!(
                        "a block of call records didn't arrive whole: starting them again (try {tries} of 3)"
                    ));
                    if all.len() > kept.len() {
                        kept = all;
                    }
                    self.quiet()?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    // ---------------- modem

    fn modem_command(&mut self, cmd: &str, secs: f64) -> Result<String, Fail> {
        self.buf.clear();
        self.send(format!("{cmd}\r").as_bytes())?;
        self.wait_result(&["OK", "ERROR"], secs)
    }

    fn dial(&mut self, setup: &CallSetup) -> Result<(), Fail> {
        self.status("Initializing modem");
        for c in ["AT"].iter().map(|s| s.to_string()).chain(setup.init.iter().cloned()) {
            let c = c.trim().to_string();
            if c.is_empty() {
                continue;
            }
            match self.modem_command(&c, 3.0) {
                Ok(r) if r == "OK" => {}
                Ok(r) => self.note(format!("modem answered {r} to {c}")),
                Err(Fail::Timeout(_)) => self.note(format!("no answer from the modem to {c}")),
                Err(e) => return Err(e),
            }
        }
        self.status("Dialing");
        self.buf.clear();
        self.modem_text.clear();
        let dial = format!("{}{}\r", setup.dial_command.trim(), setup.target.trim());
        self.send(dial.as_bytes())?;
        let secs = setup.connect_timeout.max(10);
        let r = match self.wait_result(
            &["CONNECT", "NO CARRIER", "BUSY", "NO ANSWER", "NO DIALTONE", "ERROR"],
            secs as f64,
        ) {
            Ok(r) => r,
            Err(Fail::Timeout(_)) => {
                return Err(Fail::NoConnect(
                    format!("NO ANSWER (nothing answered within {secs} seconds)"),
                    true,
                ))
            }
            Err(e) => return Err(e),
        };
        if !r.starts_with("CONNECT") {
            return Err(match sip_reason(&self.modem_text) {
                Some((why, again)) => Fail::NoConnect(format!("{r}: {why}"), again),
                None => {
                    let again = r != "ERROR" && !r.starts_with("NO DIALTONE");
                    Fail::NoConnect(r, again)
                }
            });
        }
        self.status(&r);
        if let Some(bps) = r.split_whitespace().nth(1).and_then(|s| s.parse::<f64>().ok()) {
            // the phone's modem (73K212) runs at 300 or 1200, whatever a modem's port says
            self.bytes_per_sec = if bps <= 300.0 { 30.0 } else { 120.0 };
        }
        self.data_mode = true;
        // Wait as PNM Plus does after CONNECT (half a second, then 3 seconds) so the phone is
        // listening before the station id arrives; a logon sent sooner is ignored. Then drop
        // anything left over.
        self.note(format!(
            "waiting {:.1} s for the phone to get ready",
            CONNECT_SETTLE.as_secs_f64()
        ));
        let settle_end = Instant::now() + CONNECT_SETTLE;
        while Instant::now() < settle_end {
            self.pull(Duration::from_millis(100).min(settle_end.saturating_duration_since(Instant::now())))?;
        }
        self.buf.clear();
        Ok(())
    }

    fn hang_up(&mut self, codes: &PnmCodes) {
        if self.data_mode {
            let _ = self.send(&[STX, codes.hangup, ETX]);
            let _ = self.pull(Duration::from_millis(1200));
            self.data_mode = false;
            // back to command mode and hang up, as PNM does (+++ then ATH)
            std::thread::sleep(Duration::from_millis(1100));
            self.buf.clear();
            let _ = self.wire.send(b"+++");
            self.note("PC -> modem: +++");
            std::thread::sleep(Duration::from_millis(1100));
            let _ = self.wait_result(&["OK", "NO CARRIER"], 2.0);
        }
        self.buf.clear();
        let _ = self.send(b"ATH\r");
        let _ = self.wait_result(&["OK", "NO CARRIER", "ERROR"], 3.0);
        self.wire.drop_line();
    }

    // ---------------- PNM

    fn logon(&mut self, setup: &CallSetup) -> Result<(), Fail> {
        self.status("Attempting logon");
        let msg = logon_message(&setup.station_id);
        for attempt in 0..3 {
            self.buf.clear();
            self.send(&msg)?;
            match self.wait_byte(&[LOGON_OK], 4.0, "the logon") {
                Ok(_) => break,
                Err(Fail::Timeout(_)) if attempt < 2 => continue,
                Err(Fail::Timeout(_)) => {
                    return Err(Fail::Refused(format!(
                        "Phone did not accept station id {} (check the Phone ID; a modem sending 7E1 instead of 8N1 also causes this)",
                        setup.station_id
                    )))
                }
                Err(e) => return Err(e),
            }
        }
        self.send_password(setup)
    }

    /// The password message, once the phone has taken the station id (07): the password
    /// command, then the message, sent once more if the phone refuses it.
    fn send_password(&mut self, setup: &CallSetup) -> Result<(), Fail> {
        self.status("Sending password");
        self.command_ack(setup.codes.password, "the password command")?;
        let now = chrono::Local::now().naive_local();
        let flags = if setup.set_clock { LOGON_SET_CLOCK } else { 0 };
        let f = password_frame(&setup.ani, &setup.password, now, flags);
        let hidden = format!("the password message ({} bytes, not shown)", f.len());
        self.buf.clear();
        self.send_hidden(&f, &hidden)?;
        if self.frame_answer(&f, &[ACK, NAK], PASSWORD_ANSWER, "the password message")? != ACK {
            // a wrong password, or one that arrived garbled: one more try tells which
            self.note("the phone refused the password message, sending it once more");
            self.quiet()?;
            self.command_ack(setup.codes.password, "the password command")?;
            self.buf.clear();
            self.send_hidden(&f, &hidden)?;
            if self.frame_answer(&f, &[ACK, NAK], PASSWORD_ANSWER, "the password message")? != ACK {
                return Err(Fail::Refused("Phone did not accept password".into()));
            }
        }
        self.note("Connected to phone");
        if setup.set_clock {
            self.note(format!(
                "The logon carried this computer's time ({}); the phone sets its clock from it",
                now.format("%Y-%m-%d %H:%M")
            ));
        }
        Ok(())
    }

    fn send_rates(&mut self, codes: &PnmCodes, name: &str, file: &[u8]) -> Result<(), Fail> {
        let mut head = file[..52.min(file.len())].to_vec();
        head.resize(52, 0);
        self.send_file(codes, &format!("rate file {name}"), &head, &rate_blocks(file))
    }

    /// A speed-dial file as PNM sends it (fn1F5C): a 109-byte header with its 17th byte
    /// zeroed, then the packed body from byte 168.
    fn send_speed_dial(&mut self, codes: &PnmCodes, name: &str, file: &[u8]) -> Result<(), Fail> {
        let mut head = file[..SPEED_HEADER_LEN.min(file.len())].to_vec();
        head.resize(SPEED_HEADER_LEN, 0);
        head[16] = 0;
        let blocks = packed_blocks(&file[SPEED_BODY_START.min(file.len())..]);
        self.send_file(codes, &format!("speed dial file {name}"), &head, &blocks)
    }

    /// A 168-byte-header file (a voice file) as PNM sends it (fn1F5C, fn1DBC): the first 109
    /// header bytes with the 17th zeroed, then the packed body from byte 168 in blocks.
    fn send_memory_file(&mut self, codes: &PnmCodes, what: &str, file: &[u8]) -> Result<(), Fail> {
        let mut head = file[..SPEED_HEADER_LEN.min(file.len())].to_vec();
        head.resize(SPEED_HEADER_LEN, 0);
        head[16] = 0;
        let blocks = packed_blocks(&file[SPEED_BODY_START.min(file.len())..]);
        self.send_file(codes, what, &head, &blocks)
    }

    /// A program (firmware update) file. One with the stand-in layout goes in checked pieces
    /// (`send_in_pieces`); Elcotel's own files go as PNM sends them: the 109-byte header (byte
    /// 16 kept; see `program_header`), then the packed body from byte 168 in blocks, and after
    /// the first 4 KB the phone runs the loader the file carries at the end of every block.
    fn send_program(&mut self, codes: &PnmCodes, name: &str, file: &[u8], phone_version: &str) -> Result<(), Fail> {
        let in_pieces = program_info(file).map(|i| i.in_pieces).unwrap_or(false);
        if in_pieces
            && !phone_version.is_empty()
            && !STAND_IN_LOADER_VERSIONS.iter().any(|v| phone_version.starts_with(v))
        {
            return Err(Fail::Refused(format!(
                "Not sent: {name} has the emulator's layout, which only fits phones running {}, and this phone runs {phone_version}",
                STAND_IN_LOADER_VERSIONS.join(" or ")
            )));
        }
        let head = program_header(file, phone_version);
        if head[10..16] != file[10..16] {
            self.note(format!(
                "the phone runs {phone_version}: its version goes into the file header, as PNM does for 05.01.07-05.02.02"
            ));
        }
        let what = format!("program file {name}");
        if let Some(img) = program_image(file).filter(|_| in_pieces) {
            self.note(format!(
                "Sending it in checked pieces: about {} minutes at 1200 bit/s. The phone holds the line meanwhile.",
                pieces_seconds(&img, 1200).div_ceil(60)
            ));
            return self.send_in_pieces(codes, &what, &head, &img);
        }
        let blocks = packed_blocks(&file[SPEED_BODY_START.min(file.len())..]);
        // the phone's modem (73K212) runs at 1200 bit/s at most
        let secs = download_seconds(head.len(), &blocks, 1200);
        self.note(format!(
            "Sending {} blocks: about {} minutes at 1200 bit/s (longer at 300). The phone holds the line meanwhile.",
            blocks.len(),
            secs.div_ceil(60)
        ));
        self.send_file(codes, &what, &head, &blocks)
    }

    /// A program in checked pieces: the header and one block holding the app's receiver
    /// (`RECEIVER`), which answers 06 52 58 once it runs; then each area of the program memory
    /// (`PIECE_AREAS`) is checked, written in packets where it differs, and checked again; then
    /// `E` restarts the phone into the program. An area that already holds the right bytes is
    /// skipped, so a redial after a call cut short carries on where that call stopped.
    fn send_in_pieces(&mut self, codes: &PnmCodes, what: &str, head: &[u8], img: &[u8]) -> Result<(), Fail> {
        self.send_header(codes, what, head)?;
        let mut tries = 0;
        loop {
            self.status(&format!("Downloading {what}: starting the receiver"));
            self.command_ack(codes.download, "the block command")?;
            self.buf.clear();
            let f = frame(&receiver_block());
            self.send(&f)?;
            let end = Instant::now() + Duration::from_secs_f64(f.len() as f64 / self.bytes_per_sec + BLOCK_ANSWER);
            while Instant::now() < end && !contains(&self.buf, &[0x52, 0x58]) {
                self.pull(Duration::from_millis(100))?;
            }
            if contains(&self.buf, &[0x52, 0x58]) {
                break;
            }
            match self.buf.first().copied() {
                // the firmware took the block, but didn't run the receiver
                Some(ACK | PAST_END | BAD_HEADER) => {
                    return Err(Fail::Refused(format!(
                        "The phone took the first block of the {what} but didn't start the app's receiver (it answered {:02X}); \
                         its program may not be {}",
                        self.buf[0],
                        STAND_IN_LOADER_VERSIONS.join(" or ")
                    )))
                }
                Some(NAK) if tries < 3 => {
                    tries += 1;
                    self.note("the first block arrived damaged, sending it again");
                }
                _ => {
                    self.note("no answer: the first block reached the phone damaged");
                    return Err(Fail::SentDamaged("the first block"));
                }
            }
        }
        self.note("the app's receiver runs in the phone");
        self.quiet_for(0.3)?;
        let total: usize = PIECE_AREAS.iter().map(|(a, b)| b - a).sum();
        let mut done = 0usize;
        let mut chunk = PIECE_MAX / 2;
        let mut good_run = 0;
        let mut last_good = Instant::now();
        for &(a, b) in &PIECE_AREAS {
            let want = crc16(&img[a..b]);
            if self.area_crc(a, b, &mut last_good)? == want {
                self.note(format!("{a:04X}-{:04X} already holds the program", b - 1));
                done += b - a;
                continue;
            }
            for pass in 0..2 {
                let mut off = a;
                while off < b {
                    self.status(&format!(
                        "Downloading {what}: {} of {} KB",
                        (done + off - a) / 1024,
                        total.div_ceil(1024)
                    ));
                    let (data, used) = pack_some(&img[off..b], chunk);
                    let mut p = vec![b'W', off as u8, (off >> 8) as u8];
                    p.extend(data);
                    if self.piece(&p, 0, 1.5, &mut last_good)?.is_some() {
                        off += used;
                        good_run += 1;
                        if good_run >= 4 && chunk < PIECE_MAX {
                            chunk = (chunk * 2).min(PIECE_MAX);
                            good_run = 0;
                        }
                    } else {
                        good_run = 0;
                        chunk = (chunk / 2).max(32);
                    }
                }
                if self.area_crc(a, b, &mut last_good)? == want {
                    break;
                }
                if pass == 1 {
                    return Err(Fail::Refused(format!(
                        "The phone's program memory doesn't keep what's written to it ({a:04X}-{:04X} reads back wrong)",
                        b - 1
                    )));
                }
                self.note(format!("{a:04X}-{:04X} reads back wrong, writing it again", b - 1));
            }
            done += b - a;
        }
        self.status(&format!("Downloading {what}: restarting the phone"));
        for _ in 0..3 {
            if self.piece_once(b"E", 0, 1.5)?.is_some() {
                self.note("every area checks out; the phone restarts into the program");
                return Ok(());
            }
        }
        // the receiver restarts the phone by itself when nothing more comes
        self.note("the phone didn't confirm the end, but every area checks out; it restarts by itself within 20 s");
        Ok(())
    }

    /// The CRC of an area of the phone's program memory, from the receiver.
    fn area_crc(&mut self, a: usize, b: usize, last_good: &mut Instant) -> Result<u16, Fail> {
        let n = b - a;
        loop {
            let p = [b'C', a as u8, (a >> 8) as u8, n as u8, (n >> 8) as u8];
            if let Some(r) = self.piece(&p, 2, 2.5, last_good)? {
                return Ok(u16::from_be_bytes([r[0], r[1]]));
            }
        }
    }

    /// Send a packet to the receiver until it's acknowledged; Ok(None) after a damaged or
    /// unanswered try, and Err when nothing has gone through for 15 s (the line is too bad for
    /// now: a redial carries on).
    fn piece(
        &mut self,
        data: &[u8],
        extra: usize,
        patience: f64,
        last_good: &mut Instant,
    ) -> Result<Option<Vec<u8>>, Fail> {
        let r = self.piece_once(data, extra, patience)?;
        if r.is_some() {
            *last_good = Instant::now();
        } else if last_good.elapsed() > Duration::from_secs(15) {
            self.note("nothing has gone through for 15 s: the line is too bad for now");
            return Err(Fail::SentDamaged("the program's pieces"));
        }
        Ok(r)
    }

    /// One try: the packet, then 06 and its CRC back (and `extra` bytes after them).
    fn piece_once(&mut self, data: &[u8], extra: usize, patience: f64) -> Result<Option<Vec<u8>>, Fail> {
        let p = piece_packet(data);
        let ack = [ACK, p[p.len() - 2], p[p.len() - 1]];
        self.buf.clear();
        self.send(&p)?;
        // twice the time the bytes take on the line: a packet sent again while the phone is still
        // taking in the last one would run into it and spoil both
        let end = Instant::now() + Duration::from_secs_f64(2.0 * p.len() as f64 / self.bytes_per_sec + patience);
        loop {
            if let Some(at) = self.buf.windows(3).position(|w| w == ack) {
                if self.buf.len() >= at + 3 + extra {
                    let r = self.buf[at + 3..at + 3 + extra].to_vec();
                    self.buf.clear();
                    return Ok(Some(r));
                }
            } else if contains(&self.buf, &[NAK, NAK]) {
                self.note("that piece arrived damaged; sending it again");
                return Ok(None);
            }
            if Instant::now() >= end {
                self.note("no answer to that piece; sending it again");
                // let the phone's receiver see the end of whatever it got
                self.quiet_for(0.2)?;
                return Ok(None);
            }
            self.pull(Duration::from_millis(50))?;
        }
    }

    /// Wait `secs` and forget what came meanwhile.
    fn quiet_for(&mut self, secs: f64) -> Result<(), Fail> {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        while Instant::now() < end {
            self.pull(Duration::from_millis(50))?;
        }
        self.buf.clear();
        Ok(())
    }

    /// Download command A3 and the header frame, sent again while the phone says it arrived
    /// garbled.
    fn send_header(&mut self, codes: &PnmCodes, what: &str, head: &[u8]) -> Result<(), Fail> {
        self.status(&format!("Downloading {what}"));
        let mut tries = 0;
        loop {
            self.command_ack(codes.download, "the download command")?;
            self.buf.clear();
            let f = frame(head);
            self.send(&f)?;
            match self.frame_answer(&f, &[ACK, NAK, BAD_HEADER], FRAME_ANSWER, "the file header")? {
                ACK => return Ok(()),
                BAD_HEADER => {
                    return Err(Fail::Refused(format!(
                        "Phone refused the {what}: it doesn't take this kind of file, or the version doesn't match its own (1B)"
                    )))
                }
                _ => {}
            }
            // 15: the header arrived garbled; nothing is wrong with the file
            tries += 1;
            if tries > 3 {
                return Err(Fail::Damaged("the file header"));
            }
            self.note("the header arrived damaged, sending it again");
        }
    }

    /// Download command A3 with the header frame, then A3 and one frame per block.
    fn send_file(&mut self, codes: &PnmCodes, what: &str, head: &[u8], blocks: &[Vec<u8>]) -> Result<(), Fail> {
        self.send_header(codes, what, head)?;
        for (i, b) in blocks.iter().enumerate() {
            let mut tries = 0;
            loop {
                self.status(&format!("Downloading {what}: block {} of {}", i + 1, blocks.len()));
                self.command_ack(codes.download, "the block command")?;
                self.buf.clear();
                let f = frame(b);
                self.send(&f)?;
                match self.frame_answer(&f, &[ACK, NAK, PAST_END, BAD_HEADER], BLOCK_ANSWER, "a file block")? {
                    ACK => break,
                    BAD_HEADER => {
                        return Err(Fail::Refused(format!(
                            "Phone refused block {} of the {what}: it isn't expecting a file (1B)",
                            i + 1
                        )))
                    }
                    PAST_END => {
                        return Err(Fail::Refused(format!(
                            "Phone refused block {} of the {what}: the data ran past the end of the file (19)",
                            i + 1
                        )))
                    }
                    _ => {}
                }
                tries += 1;
                if tries > 3 {
                    self.note(format!("the phone kept rejecting block {} of the {what}", i + 1));
                    return Err(Fail::Damaged("a file block"));
                }
                self.note("block rejected, sending it again");
            }
        }
        Ok(())
    }

    /// Send the phone frames it checks and then refuses, until one arrives damaged: shows how
    /// well the line can carry a download, without changing anything in the phone. A download
    /// header with its third byte 01 is refused (1B) once its sum proves right.
    fn line_test(&mut self, codes: &PnmCodes) -> Result<String, Fail> {
        const FRAMES: usize = 10;
        let mut x = 0x5Au32;
        let mut data: Vec<u8> = (0..600)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (x >> 16) as u8
            })
            .collect();
        data[..6].copy_from_slice(&[0, 0, 1, 0, 0, 0x80]);
        data[16] = 0;
        let f = frame(&data);
        let secs = f.len() as f64 / self.bytes_per_sec;
        for n in 0..FRAMES {
            self.status(&format!("Testing the line: frame {} of {FRAMES}", n + 1));
            self.command_ack(codes.download, "the download command")?;
            self.buf.clear();
            self.send(&f)?;
            match self.frame_answer(&f, &[ACK, NAK, BAD_HEADER], FRAME_ANSWER, "a test frame") {
                Ok(BAD_HEADER) => {}
                Ok(ACK) => {
                    return Err(Fail::Refused(
                        "The phone took a test frame it should refuse; the line test stopped".into(),
                    ))
                }
                Ok(_) | Err(Fail::SentDamaged(_)) => {
                    return Ok(format!(
                        "{n} frames ({:.0} seconds of data) arrived whole, then one arrived damaged",
                        n as f64 * secs
                    ))
                }
                Err(e) => return Err(e),
            }
        }
        Ok(format!(
            "all {FRAMES} frames ({:.0} seconds of data) arrived whole",
            FRAMES as f64 * secs
        ))
    }
    fn store(&mut self, codes: &PnmCodes) -> Result<bool, Fail> {
        self.status("Storing settings in the phone's EEPROM");
        self.buf.clear();
        self.send(&[STX, codes.store, ETX])?;
        let b = self.wait_byte(&[STORED, NOT_STORED, NAK], 45.0, "the store command")?;
        if b != STORED {
            // The firmware stores only when its options carry the signature a PNM options-file
            // download writes (and the rate and option checksums match); a factory-fresh phone
            // answers 0C. The rates still work from battery RAM.
            self.note(
                "phone refused to store (0C): its options haven't been programmed by an options-file download, \
                 or the checksums over its rates and settings (a new speed-dial table is inside one) don't match. \
                 The new settings work from battery RAM, which keeps them through a restart (the phone fixes the options' checksums after each download), but they aren't saved in its EEPROM.",
            );
            return Ok(false);
        }
        self.command_ack(codes.reload, "the reload command")?;
        Ok(true)
    }

    fn run_ops(&mut self, setup: &CallSetup, ops: &[Op], rep: &mut Report) -> Result<(), Fail> {
        let c = setup.codes.clone();
        for op in ops {
            self.check()?;
            let missing = |rep: &mut Report, s: &mut Self| {
                let t = format!(
                    "{}: the phone command for this isn't known yet (set it in Modem settings)",
                    op.label()
                );
                s.note(t.clone());
                rep.skipped.push(t);
            };
            match op {
                Op::Versions => match c.versions {
                    Some(cmd) => {
                        self.status("Getting software versions");
                        if let Ok(d) = self.query(cmd, "the version request")? {
                            rep.versions = Some(decode_versions(&d));
                        }
                    }
                    None => missing(rep, self),
                },
                Op::Status => match c.status {
                    Some(cmd) => {
                        self.status("Getting phone status");
                        rep.status = self.read_status(cmd, c.status_peek)?;
                        let odd = rep
                            .status
                            .as_ref()
                            .filter(|s| !s.totalizer_is_set())
                            .map(|s| s.totalizer_raw);
                        if let Some(raw) = odd {
                            self.note(format!(
                                "The phone's totalizer holds {raw:08X}, not a real amount: it was never set. \
                                 \"Set Totalizer\" puts in a starting amount."
                            ));
                        }
                    }
                    None => missing(rep, self),
                },
                Op::Counters => match c.counters {
                    Some(cmd) => {
                        self.status("Getting call counters");
                        if let Ok(d) = self.query(cmd, "the call counter request")? {
                            rep.counters = decode_counters(&d);
                        }
                    }
                    None => missing(rep, self),
                },
                Op::GetTime => match c.get_time {
                    Some(cmd) => {
                        self.status("Reading the phone's clock");
                        if let Ok(d) = self.query(cmd, "the time request")? {
                            rep.clock = Some(match decode_clock(&d) {
                                Some(t) => t.format("%Y-%m-%d %H:%M:%S").to_string(),
                                None => clock_text(&d),
                            });
                        }
                    }
                    None => missing(rep, self),
                },
                Op::SetTime => match c.set_time {
                    // A separate set-clock command, if one is ever configured.
                    Some(cmd) => {
                        self.status("Sending new time");
                        self.command_ack(cmd, "the set time command")?;
                        let t = chrono::Local::now().naive_local();
                        rep.clock_set = self.data_ack(&frame(&clock_bytes(t)), "the new time")?;
                    }
                    // As PNM does it: the logon set the clock; read it back to make sure.
                    None if setup.set_clock => match c.get_time {
                        Some(cmd) => {
                            self.status("Checking the phone's clock");
                            if let Ok(d) = self.query(cmd, "the time request")? {
                                let now = chrono::Local::now().naive_local();
                                match decode_clock(&d) {
                                    Some(t) => {
                                        let off = (t - now).num_seconds();
                                        rep.clock = Some(t.format("%Y-%m-%d %H:%M:%S").to_string());
                                        rep.clock_set = off.abs() <= 120;
                                        self.note(if rep.clock_set {
                                            format!("Phone clock set: it reads {} (this computer: {})", t.format("%Y-%m-%d %H:%M:%S"), now.format("%H:%M:%S"))
                                        } else {
                                            format!(
                                                "Phone clock reads {}, {} minutes from this computer's time: it did not take the new time",
                                                t.format("%Y-%m-%d %H:%M:%S"),
                                                off / 60
                                            )
                                        });
                                    }
                                    None => self.note(format!("clock reply not understood: {}", hex(&d))),
                                }
                            }
                        }
                        None => {
                            rep.clock_set = true;
                            self.note("Phone clock set at logon (no clock command configured to read it back)");
                        }
                    },
                    None => missing(rep, self),
                },
                Op::Smdr => match (c.smdr_header, c.smdr_block) {
                    (Some(h), Some(b)) => {
                        self.status("Getting SMDR records");
                        let all = self.read_smdr(h, b)?;
                        rep.smdr = decode_smdr(&all);
                        rep.smdr_done = true;
                    }
                    _ => missing(rep, self),
                },
                Op::SendRates { name, bytes } => {
                    self.send_rates(&c, name, bytes)?;
                    rep.rates_sent = Some(name.clone());
                }
                Op::SendSpeedDial { name, bytes } => {
                    self.send_speed_dial(&c, name, bytes)?;
                    rep.speed_dial_sent = Some(name.clone());
                    self.note(
                        "Speed dials are in place. The phone only places them if call type 17 (speed dial) is \
                         routed in its options (C261); with factory options it refuses them.",
                    );
                }
                Op::SendVoice { name, bytes } => {
                    let info = memory_file_info(bytes)
                        .map_err(|e| Fail::Refused(format!("Voice file {name} not sent: {e}")))?;
                    if !info.problems.is_empty() {
                        return Err(Fail::Refused(format!(
                            "Voice file {name} not sent: {}",
                            info.problems.join("; ")
                        )));
                    }
                    self.note(format!("voice file {name}: {}", info.summary()));
                    self.send_memory_file(&c, &format!("voice file {name}"), bytes)?;
                    rep.voice_sent = Some(name.clone());
                }
                Op::SetCallHome { number, alarms } => {
                    let field =
                        host_number_field(number).map_err(|e| Fail::Refused(format!("Call home not set: {e}")))?;
                    self.status("Setting the call-home number");
                    self.note(format!(
                        "host number {number} goes to option C984; alarms {alarms:?} call home (CAC5-CAC9)"
                    ));
                    self.send_memory_file(&c, "the host number", &memory_write_file(HOST_NUMBER_AT, &field))?;
                    self.send_memory_file(
                        &c,
                        "the call-home alarms",
                        &memory_write_file(CALL_HOME_ALARMS_AT, &call_home_bits(alarms)),
                    )?;
                    rep.call_home_set = Some((number.clone(), alarms.clone()));
                    rep.stored = Some(self.store(&c)?);
                }
                Op::SendProgram {
                    name,
                    bytes,
                    phone_version,
                } => {
                    // the version the phone reported on this call, else the one on file
                    let v = rep
                        .versions
                        .as_ref()
                        .map(|v| v.program.clone())
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| phone_version.clone());
                    self.send_program(&c, name, bytes, &v)?;
                    rep.program_sent = Some(name.clone());
                    self.note(
                        "Program sent. When the phone starts again it checks the program (its ELCOTEL mark, \
                         checksum and version) and runs it, or raises alarm 14 (bad downloaded program) and keeps \
                         running from its EPROM. Read the software version on the next call to see which one runs.",
                    );
                    // the phone restarts into the new program: nothing more on this call
                    break;
                }
                Op::SetTotalizer(nickels) => match c.set_totalizer {
                    Some(cmd) => {
                        self.status("Setting the totalizer");
                        self.write_value(cmd, &nickels.to_le_bytes(), "the set totalizer command")?;
                        // read it back to make sure
                        match c.status_peek.or(c.status) {
                            Some(q) => {
                                let now = self
                                    .query(q, "the status request")?
                                    .ok()
                                    .and_then(|d| decode_status(&d));
                                if let Some(s) = now {
                                    if s.totalizer_raw == *nickels {
                                        self.note(format!("Totalizer set: the phone reads ${:.2}", s.totalizer));
                                        rep.totalizer_set = Some(s.totalizer);
                                    } else {
                                        self.note(format!(
                                            "The phone took the command, but its totalizer reads {:08X}, not {nickels:08X}",
                                            s.totalizer_raw
                                        ));
                                    }
                                    // what was read before this is out of date
                                    if let Some(old) = rep.status.as_mut() {
                                        old.totalizer = s.totalizer;
                                        old.totalizer_raw = s.totalizer_raw;
                                    }
                                }
                            }
                            None => rep.totalizer_set = Some(*nickels as f64 * 0.05),
                        }
                    }
                    None => missing(rep, self),
                },
                Op::LineTest => rep.line_test = Some(self.line_test(&c)?),
                Op::ClearAlarms => match c.clear_alarms {
                    Some(cmd) => {
                        self.status("Clearing the alarms");
                        // the phone answers with its status, the alarms now zero
                        if let Ok(d) = self.query(cmd, "the clear alarms command")? {
                            let left = decode_status(&d).map(|s| s.alarms).unwrap_or_default();
                            rep.alarms_cleared = left.is_empty();
                            self.note(if left.is_empty() {
                                "The phone's alarms are cleared".to_string()
                            } else {
                                format!("The phone still reports alarms {left:?}")
                            });
                        }
                    }
                    None => missing(rep, self),
                },
                Op::Store => {
                    rep.stored = Some(self.store(&c)?);
                }
                Op::RamImage => match c.ram_image {
                    Some(cmd) => {
                        self.status("Reading the phone's data block");
                        if let Ok(d) = self.query(cmd, "the data block request")? {
                            rep.ram_image = Some(d);
                        }
                    }
                    None => missing(rep, self),
                },
                Op::Raw(cmd) => {
                    self.buf.clear();
                    self.send(&[STX, *cmd, ETX])?;
                    let end = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < end {
                        self.pull(Duration::from_millis(200))?;
                    }
                    rep.raw.push((*cmd, std::mem::take(&mut self.buf)));
                }
            }
        }
        Ok(())
    }

    /// The whole call: dial, log on, do the operations, hang up.
    pub fn call(&mut self, setup: &CallSetup, ops: &[Op]) -> Report {
        let mut rep = Report::default();
        let r = (|| -> Result<(), Fail> {
            self.dial(setup)?;
            rep.connected = true;
            self.logon(setup)?;
            rep.logged_on = true;
            self.run_ops(setup, ops, &mut rep)
        })();
        rep.result = match &r {
            Ok(()) => "Completed".into(),
            Err(e) => e.to_string(),
        };
        if let Err(e) = &r {
            rep.worth_redialing = e.worth_redialing();
            rep.busy = e.busy();
            rep.redial_after = e.redial_after();
            self.note(format!("Terminating call: {e}"));
        }
        self.status("Hanging up");
        self.hang_up(&setup.codes);
        self.note(format!("Call ended: {}", rep.result));
        rep
    }

    // ---------------- call home

    /// Take the built-in SIP modem's "SIP: ..." lines (registration, incoming calls) out of
    /// what's waiting to be read (the log already has them, as modem text) and show the
    /// registration in the status.
    fn note_sip_lines(&mut self) {
        let mut kept = Vec::with_capacity(self.buf.len());
        let mut i = 0;
        while i < self.buf.len() {
            let end = self.buf[i..]
                .iter()
                .position(|b| matches!(b, b'\r' | b'\n'))
                .map(|p| i + p);
            let Some(end) = end else {
                kept.extend_from_slice(&self.buf[i..]);
                break;
            };
            let line = &self.buf[i..end];
            if let Some(text) = line.strip_prefix(b"SIP: ") {
                let text = String::from_utf8_lossy(text).trim().to_string();
                if text.starts_with("registered") {
                    self.status("Waiting for a phone to call home (registered with the SIP server)");
                } else if text.contains("refused") || text.contains("no reply") {
                    self.status("Waiting for a phone to call home (not registered: see the log)");
                }
            } else {
                kept.extend_from_slice(&self.buf[i..=end]);
            }
            i = end + 1;
        }
        self.buf = kept;
    }

    /// Wait for the modem to ring, then answer (ATA) and wait for the carrier.
    fn wait_for_ring(&mut self, setup: &CallSetup) -> Result<(), Fail> {
        self.status("Initializing modem");
        // ATS0=0: the modem doesn't pick up by itself; the program answers when it rings
        let cmds = ["AT".to_string()]
            .into_iter()
            .chain(setup.init.iter().cloned())
            .chain(["ATS0=0".to_string()]);
        for c in cmds {
            let c = c.trim().to_string();
            if c.is_empty() {
                continue;
            }
            match self.modem_command(&c, 3.0) {
                Ok(r) if r == "OK" => {}
                Ok(r) => self.note(format!("modem answered {r} to {c}")),
                Err(Fail::Timeout(_)) => self.note(format!("no answer from the modem to {c}")),
                Err(e) => return Err(e),
            }
        }
        self.status("Waiting for a phone to call home");
        self.note("waiting for the line to ring");
        // (a RING that came with the last OK is still in `buf`)
        self.modem_text.clear();
        loop {
            self.note_sip_lines();
            match self.wait_result(&["RING"], 2.0) {
                Ok(_) => break,
                Err(Fail::Timeout(_)) => {
                    self.note_sip_lines();
                    // keep a line still arriving
                    let keep = self.buf.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
                    self.buf.drain(..keep);
                }
                Err(e) => return Err(e),
            }
        }
        self.note_sip_lines();
        self.status("Answering");
        self.buf.clear();
        self.modem_text.clear();
        self.send(b"ATA\r")?;
        let secs = setup.connect_timeout.max(30);
        let r = match self.wait_result(&["CONNECT", "NO CARRIER", "NO ANSWER", "ERROR"], secs as f64) {
            Ok(r) => r,
            Err(Fail::Timeout(_)) => {
                return Err(Fail::NoConnect(
                    format!("the modems didn't connect within {secs} seconds of answering"),
                    true,
                ))
            }
            Err(e) => return Err(e),
        };
        if !r.starts_with("CONNECT") {
            return Err(Fail::NoConnect(format!("{r} after answering the call"), true));
        }
        self.status(&r);
        if let Some(bps) = r.split_whitespace().nth(1).and_then(|s| s.parse::<f64>().ok()) {
            self.bytes_per_sec = if bps <= 300.0 { 30.0 } else { 120.0 };
        }
        self.data_mode = true;
        Ok(())
    }

    /// The host's side of the call-home logon (the phone's routine 9F28): ask with an empty
    /// frame (02 03), the phone says who it is (06 02 <station id> 03), send that back, and the
    /// phone accepts (07). Returns the station id. The phone can miss the first question
    /// right after the carrier comes up, so it's asked again every 6 seconds.
    fn call_home_logon(&mut self) -> Result<String, Fail> {
        self.status("Asking the phone who it is");
        let settle = Instant::now() + Duration::from_secs(1);
        while Instant::now() < settle {
            self.pull(Duration::from_millis(100))?;
        }
        for attempt in 1..=CALL_HOME_ASKS {
            self.buf.clear();
            self.send(&CALL_HOME_ASK)?;
            let end = Instant::now() + Duration::from_secs(6);
            let mut last = Instant::now();
            let found = loop {
                // the whole answer: nothing more for a moment (a byte takes 33 ms at 300 bit/s)
                if last.elapsed() >= Duration::from_millis(400) {
                    if let Some(a) = call_home_answer(&self.buf) {
                        break Some(a);
                    }
                }
                if Instant::now() >= end {
                    break call_home_answer(&self.buf);
                }
                if self.pull(Duration::from_millis(100))? > 0 {
                    last = Instant::now();
                }
            };
            let Some((at, id)) = found else {
                self.note(format!("no answer yet (asked {attempt} of {CALL_HOME_ASKS} times)"));
                continue;
            };
            let reply = self.buf[at.clone()].to_vec();
            self.buf.drain(..at.end);
            self.note(format!("the phone says it is station id {id}; sending that back"));
            self.send(&reply)?;
            match self.wait_byte(&[LOGON_OK], 5.0, "the call-home logon") {
                Ok(_) => {
                    self.note("the phone accepted (07)");
                    return Ok(id);
                }
                Err(Fail::Timeout(_)) => self.note("the phone didn't accept that; asking again"),
                Err(e) => return Err(e),
            }
        }
        Err(Fail::Refused(
            "The phone that called didn't say who it is (no 06 02 ... 03 answer to 02 03)".into(),
        ))
    }

    /// Answer one call home: wait for the line to ring, answer, learn which phone it is,
    /// log on with that phone's password and do its operations, then hang up.
    pub fn answer(&mut self, setup: &CallSetup, phones: &[HomePhone]) -> Report {
        let mut rep = Report::default();
        let r = (|| -> Result<(), Fail> {
            self.wait_for_ring(setup)?;
            rep.connected = true;
            let id = self.call_home_logon()?;
            rep.caller_id = Some(id.clone());
            let Some(p) = phones.iter().find(|p| same_station(&p.station_id, &id)) else {
                return Err(Fail::Refused(format!(
                    "A phone with station id {id} called home, but no saved phone has that Phone ID"
                )));
            };
            rep.caller_ani = Some(p.ani.clone());
            self.note(format!("it is phone {} (station id {id})", p.ani));
            let mut s = setup.clone();
            s.station_id = p.station_id.clone();
            s.password = p.password.clone();
            s.ani = p.ani.clone();
            self.send_password(&s)?;
            rep.logged_on = true;
            self.run_ops(&s, &p.ops, &mut rep)
        })();
        rep.result = match &r {
            Ok(()) => "Completed".into(),
            Err(e) => e.to_string(),
        };
        if let Err(e) = &r {
            self.note(format!("Ending the call: {e}"));
        }
        self.status("Hanging up");
        self.hang_up(&setup.codes);
        self.note(format!("Call ended: {}", rep.result));
        rep
    }
}

/// How many times the host asks a calling phone who it is.
const CALL_HOME_ASKS: u32 = 6;
/// The host's question to a phone that called: an empty frame.
pub const CALL_HOME_ASK: [u8; 2] = [STX, ETX];

/// Where the first host number is kept (option C984, bank-3 battery RAM 1984): a digit count,
/// then one digit a byte, 16 bytes in all. The second number follows at C994.
pub const HOST_NUMBER_AT: u16 = 0x1984;
/// The alarms that call home (options CAC5-CAC9): one bit per alarm, alarm n at byte (n-1)/8,
/// bit (n-1)%8 (routine CC7A).
pub const CALL_HOME_ALARMS_AT: u16 = 0x1AC5;
/// Alarms set to call home unless chosen otherwise: the factory's 5 (rates reloaded), the
/// money and service alarms, and 4, raised at every start-up, so a phone also calls when it
/// restarts.
pub const DEFAULT_CALL_HOME_ALARMS: &[u8] = &[3, 4, 5, 6, 7, 9, 14, 16, 18, 20, 28];

/// A file the phone's download command puts at `addr` in its bank-3 battery RAM (header byte 2
/// = 3, bytes 0-1 the address, bytes 4-5 the length; see `memory_file_info`).
pub fn memory_write_file(addr: u16, data: &[u8]) -> Vec<u8> {
    let mut f = vec![0u8; SPEED_BODY_START];
    f[..2].copy_from_slice(&addr.to_le_bytes());
    f[2] = 3;
    f[4..6].copy_from_slice(&(data.len() as u16).to_le_bytes());
    f.extend_from_slice(&pack_some(data, usize::MAX).0);
    f
}

/// The host number option's 16 bytes for `number` (digits only, at most 15).
pub fn host_number_field(number: &str) -> Result<[u8; 16], String> {
    let digits: Vec<u8> = number
        .chars()
        .filter(|c| c.is_ascii_digit())
        .map(|c| c as u8 - b'0')
        .collect();
    if digits.is_empty() {
        return Err("no number to call home to".into());
    }
    if digits.len() > 15 {
        return Err(format!("{number}: a host number has at most 15 digits"));
    }
    let mut f = [0u8; 16];
    f[0] = digits.len() as u8;
    f[1..1 + digits.len()].copy_from_slice(&digits);
    Ok(f)
}

/// Options CAC5-CAC9 for these alarms (1-40).
pub fn call_home_bits(alarms: &[u8]) -> [u8; 5] {
    let mut b = [0u8; 5];
    for &a in alarms.iter().filter(|a| (1..=40).contains(*a)) {
        let i = (a - 1) as usize;
        b[i / 8] |= 1 << (i % 8);
    }
    b
}

/// Alarms from a list like "3,4,5" (blank: the defaults).
pub fn parse_alarm_list(text: &str) -> Result<Vec<u8>, String> {
    if text.trim().is_empty() {
        return Ok(DEFAULT_CALL_HOME_ALARMS.to_vec());
    }
    let mut v = Vec::new();
    for part in text.split([',', ' ', ';']).filter(|p| !p.trim().is_empty()) {
        match part.trim().parse::<u8>() {
            Ok(n) if (1..=40).contains(&n) => {
                if !v.contains(&n) {
                    v.push(n)
                }
            }
            _ => return Err(format!("{part}: alarms are numbers from 1 to 40")),
        }
    }
    v.sort();
    Ok(v)
}

/// A phone that may call home: its station id, and how to log on to it and what to do once
/// it's known.
#[derive(Clone, Debug)]
pub struct HomePhone {
    pub station_id: String,
    pub ani: String,
    pub password: String,
    pub ops: Vec<Op>,
}

/// The phone's answer to `CALL_HOME_ASK` in `buf`: where the frame `06 02 <id> 03` is, and the
/// station id it carries. The id comes one digit a byte, or (a 10-digit id, C0D5 bit 7) packed
/// two digits a byte as `logon_message` packs it. A digit 3 is the same byte as the end mark,
/// so the frame runs to the last 03: read it once the phone has stopped sending.
pub fn call_home_answer(buf: &[u8]) -> Option<(std::ops::Range<usize>, String)> {
    let s = buf.windows(2).position(|w| w == [ACK, STX])?;
    let e = s + 2 + buf[s + 2..].iter().rposition(|&b| b == ETX)?;
    let id = &buf[s + 2..e];
    let digits: String = if !id.is_empty() && id.len() <= 10 && id.iter().all(|&d| d <= 9) {
        id.iter().map(|d| (b'0' + d) as char).collect()
    } else if id.len() == 5 && id[0] >= 0x80 {
        let mut v = vec![((id[0] - 0x80) >> 4) + 2, id[0] & 15];
        for b in &id[1..] {
            v.push(b >> 4);
            v.push(b & 15);
        }
        if v.iter().any(|&d| d > 9) {
            return None;
        }
        v.iter().map(|d| (b'0' + d) as char).collect()
    } else {
        return None;
    };
    Some((s..e + 1, digits))
}

/// Two station ids name the same phone: the same digits, leading zeros aside.
pub fn same_station(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        let d: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
        let t = d.trim_start_matches('0').to_string();
        if t.is_empty() && !d.is_empty() {
            "0".to_string()
        } else {
            t
        }
    };
    let (a, b) = (norm(a), norm(b));
    !a.is_empty() && a == b
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Run one call on a background thread; events arrive on `tx`, ending with `Done`.
pub fn spawn_call(setup: CallSetup, ops: Vec<Op>, tx: Sender<LinkEvent>, cancel: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let rep = match open_wire(&setup) {
            Ok(w) => {
                let mut s = Session::new(w, Some(tx.clone()), cancel);
                s.note(format!("Opened {}", opened(&setup)));
                s.call(&setup, &ops)
            }
            Err(e) => {
                let _ = tx.send(LinkEvent::Log(e.clone()));
                Report {
                    result: e,
                    ..Default::default()
                }
            }
        };
        let _ = tx.send(LinkEvent::Done(Box::new(rep)));
    });
}

fn opened(setup: &CallSetup) -> String {
    match setup.connection {
        Connection::Serial => format!("{} at {} bit/s, 8N1", setup.serial_port, setup.baud),
        Connection::Tcp => format!("modem at {}", setup.tcp_addr),
        Connection::Sip => match &setup.sip {
            Ok(c) => format!(
                "built-in SIP modem through {}:{}, characters 8N1",
                c.server.trim(),
                c.port
            ),
            Err(_) => "built-in SIP modem".into(),
        },
        Connection::Simulated => "simulator".into(),
    }
}

/// Why calls home can't be taken on this connection, if they can't.
pub fn answer_refusal(setup: &CallSetup) -> Option<String> {
    match setup.connection.or_serial() {
        Connection::Sip => match &setup.sip {
            Ok(c) if !c.server.trim().is_empty() && !c.user.trim().is_empty() => None,
            _ => Some(
                "The built-in SIP modem needs a SIP account to take calls home: fill in the server, user name \
                 and password in Modem Settings."
                    .into(),
            ),
        },
        _ => None,
    }
}

/// The modem to wait on: the built-in SIP modem registers with the SIP server so calls to the
/// account's number come here; the others are opened as for a call.
fn open_answer_wire(setup: &CallSetup) -> Result<Box<dyn Wire>, String> {
    match (&setup.connection, &setup.sip) {
        (Connection::Sip, Ok(cfg)) => Ok(Box::new(SipWire {
            m: crate::sip::SipModem::listen(cfg.clone()),
        })),
        _ => open_wire(setup),
    }
}

/// Wait for one call home on a background thread (see `Session::answer`); events arrive on
/// `tx`, ending with `Done`. Cancelling stops the wait.
pub fn spawn_answer(setup: CallSetup, phones: Vec<HomePhone>, tx: Sender<LinkEvent>, cancel: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let rep = match answer_refusal(&setup).map_or_else(|| open_answer_wire(&setup), Err) {
            Ok(w) => {
                let mut s = Session::new(w, Some(tx.clone()), cancel);
                s.note(format!("Opened {} to wait for calls home", opened(&setup)));
                s.answer(&setup, &phones)
            }
            Err(e) => {
                let _ = tx.send(LinkEvent::Log(e.clone()));
                Report {
                    result: e,
                    ..Default::default()
                }
            }
        };
        let _ = tx.send(LinkEvent::Done(Box::new(rep)));
    });
}

/// Command-line wait for a call home, for checking without the window:
///   payphone-manager --answer <COMx | host:port | sip> [what...]
/// The calling phone is looked up among the saved phones by its station id; `ANSWER_AS=<station
/// id>,<password>` answers for a phone that isn't saved (its number then comes from `ANI`).
/// `sip` waits on the built-in SIP modem with the saved SIP account, or with
/// `SIP_ACCOUNT=<server[:port]>,<user>,<password>` (for a test server).
pub fn cli_answer(args: &[String]) -> i32 {
    let Some(port) = args.first() else {
        eprintln!("usage: --answer <COMx | host:port | sip> [{CLI_WORDS}]");
        return 2;
    };
    let ops = if args.len() > 1 {
        match cli_ops(&args[1..]) {
            Ok(o) => o,
            Err(code) => return code,
        }
    } else {
        vec![Op::Status, Op::Counters]
    };
    let db = crate::model::Db::load_or_sample();
    let mut phones: Vec<HomePhone> = match std::env::var("ANSWER_AS") {
        Ok(v) => {
            let (id, pw) = v.split_once(',').unwrap_or((v.as_str(), ""));
            vec![HomePhone {
                station_id: id.trim().to_string(),
                ani: std::env::var("ANI").unwrap_or_else(|_| "5550100".into()),
                password: pw.to_string(),
                ops: ops.clone(),
            }]
        }
        Err(_) => Vec::new(),
    };
    phones.extend(
        db.phones
            .iter()
            .filter(|p| !p.phone_id.trim().is_empty())
            .map(|p| HomePhone {
                station_id: p.phone_id.clone(),
                ani: p.ani.clone(),
                password: p.password.clone(),
                ops: ops.clone(),
            }),
    );
    let sip = port.eq_ignore_ascii_case("sip");
    let tcp = !sip && port.contains(':') && !port.to_ascii_uppercase().starts_with("COM");
    let setup = CallSetup {
        connection: if sip {
            Connection::Sip
        } else if tcp {
            Connection::Tcp
        } else {
            Connection::Serial
        },
        sip: match std::env::var("SIP_ACCOUNT") {
            Ok(v) => {
                let mut p = v.splitn(3, ',');
                let server = p.next().unwrap_or("").trim();
                let (host, port) = match server.rsplit_once(':') {
                    Some((h, n)) => (h, n.parse().unwrap_or(5060)),
                    None => (server, 5060),
                };
                Ok(crate::sip::SipConfig {
                    server: host.to_string(),
                    port,
                    user: p.next().unwrap_or("").trim().to_string(),
                    password: p.next().unwrap_or("").to_string(),
                    ..Default::default()
                })
            }
            Err(_) => crate::calls::sip_account(&db.settings),
        },
        serial_port: port.clone(),
        baud: 9600,
        tcp_addr: port.clone(),
        init: std::env::var("MODEM_INIT")
            .map(|s| s.split(';').map(|x| x.to_string()).collect())
            .unwrap_or_default(),
        dial_command: String::new(),
        target: String::new(),
        connect_timeout: 60,
        station_id: String::new(),
        password: String::new(),
        ani: String::new(),
        set_clock: std::env::var("NOCLOCK").is_err() || ops.iter().any(|o| matches!(o, Op::SetTime)),
        codes: PnmCodes::default(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    // ANSWER_SECS=n: stop waiting after n seconds (the SIP modem then takes its registration back)
    if let Some(secs) = std::env::var("ANSWER_SECS").ok().and_then(|v| v.parse::<u64>().ok()) {
        let c = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            c.store(true, Ordering::Relaxed);
        });
    }
    spawn_answer(setup, phones, tx, cancel);
    match cli_print(rx) {
        Some(r) if r.result == "Completed" => 0,
        _ => 1,
    }
}

/// Command-line call, for checking a modem and a phone without the window:
///   payphone-manager --call <COMx | host:port> <dial target> <station id> <password> [what...]
/// what: see `CLI_WORDS`  (default: versions status counters)
pub fn cli_call(args: &[String]) -> i32 {
    if args.len() < 4 {
        eprintln!("usage: --call <COMx | host:port | sip> <dial target> <station id> <password> [{CLI_WORDS}]");
        return 2;
    }
    let port = &args[0];
    let sip = port.eq_ignore_ascii_case("sip");
    let tcp = !sip && port.contains(':') && !port.to_ascii_uppercase().starts_with("COM");
    let ops = match cli_ops(&args[4..]) {
        Ok(o) => o,
        Err(code) => return code,
    };
    let setup = CallSetup {
        connection: if sip {
            Connection::Sip
        } else if tcp {
            Connection::Tcp
        } else {
            Connection::Serial
        },
        sip: crate::calls::sip_account(&crate::model::Db::load_or_sample().settings),
        serial_port: port.clone(),
        baud: 9600,
        tcp_addr: port.clone(),
        init: std::env::var("MODEM_INIT")
            .map(|s| s.split(';').map(|x| x.to_string()).collect())
            .unwrap_or_default(),
        dial_command: std::env::var("DIAL_CMD").unwrap_or_else(|_| "ATDT".into()),
        target: args[1].clone(),
        connect_timeout: std::env::var("CONNECT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60),
        station_id: args[2].clone(),
        password: args[3].clone(),
        ani: std::env::var("ANI").unwrap_or_else(|_| "5550100".into()),
        // PNM sets the clock at every logon; NOCLOCK=1 leaves it alone (unless setclock is asked).
        set_clock: std::env::var("NOCLOCK").is_err() || ops.iter().any(|o| matches!(o, Op::SetTime)),
        codes: PnmCodes::default(),
    };
    match cli_run(setup, ops) {
        Some(r) if r.result == "Completed" => 0,
        _ => 1,
    }
}

const CLI_WORDS: &str =
    "versions status counters smdr clock setclock totalizer:AMOUNT clearalarms linetest ram store raw:XX \
                         rates:FILE speed:FILE|20=NUMBER,... program:FILE voice:FILE callhome:NUMBER[:ALARMS]";

/// Command-line call to a phone saved in the program, with its saved ID, password and modem
/// settings, redialing as Modem Settings say:
///   payphone-manager --call-phone <phone number> [what...]
/// "rates" and "speed" alone send the files assigned to the phone.
pub fn cli_call_phone(args: &[String]) -> i32 {
    let Some(number) = args.first() else {
        eprintln!("usage: --call-phone <saved phone's number> [{CLI_WORDS} rates speed program]");
        return 2;
    };
    let digits = |s: &str| s.chars().filter(|c| c.is_ascii_digit()).collect::<String>();
    let db = crate::model::Db::load_or_sample();
    let Some(p) = db.phones.iter().find(|p| digits(&p.ani) == digits(number)) else {
        eprintln!("no phone {number} is saved in the program");
        return 2;
    };
    let mut names: Vec<String> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    for w in &args[1..] {
        match w.as_str() {
            "rates" => names.push("Download Rates".into()),
            "speed" => names.push("Download Speed Dial".into()),
            "program" => names.push("Download Program".into()),
            "voice" => names.push("Download Voice".into()),
            _ => words.push(w.clone()),
        }
    }
    let mut ops = if words.is_empty() && !names.is_empty() {
        Vec::new()
    } else {
        match cli_ops(&words) {
            Ok(o) => o,
            Err(code) => return code,
        }
    };
    let (files, notes) = db.ops_for(p, &names, None);
    for n in notes {
        println!("Note: {n}");
    }
    ops.extend(files);
    if ops.is_empty() {
        return 2;
    }
    let mut setup = db.call_setup(p);
    if std::env::var("NOCLOCK").is_ok() {
        setup.set_clock = false;
    }
    if ops.iter().any(|o| matches!(o, Op::SetTime)) {
        setup.set_clock = true;
    }
    let (mut redials, mut busy) = (0, 0);
    loop {
        match cli_run(setup.clone(), ops.clone()) {
            Some(r) if r.result == "Completed" => return 0,
            Some(r) if r.worth_redialing && crate::calls::may_redial(&db.settings, &r, redials, busy) => {
                let gap = crate::calls::redial_gap(&db.settings, &r);
                if r.busy {
                    busy += 1;
                    println!(
                        "--- the line is busy: dialing again in {:.1} s (busy {busy} of {}) ---",
                        gap.as_secs_f64(),
                        crate::calls::BUSY_TRIES
                    );
                } else {
                    redials += 1;
                    println!(
                        "--- redial {redials} of {} in {:.1} s ---",
                        db.settings.redial_tries,
                        gap.as_secs_f64()
                    );
                }
                std::thread::sleep(gap);
            }
            _ => return 1,
        }
    }
}

/// The operations named on the command line. `Err` is the exit code.
fn cli_ops(words: &[String]) -> Result<Vec<Op>, i32> {
    let mut ops = Vec::new();
    for w in words {
        match w.as_str() {
            "clearalarms" => ops.push(Op::ClearAlarms),
            "linetest" => ops.push(Op::LineTest),
            w if w.starts_with("totalizer:") => match w[10..].trim_start_matches('$').parse::<f64>() {
                // any amount the phone's counter can hold
                Ok(v) if (0.0..=u32::MAX as f64 * 0.05).contains(&v) => {
                    ops.push(Op::SetTotalizer((v / 0.05).round() as u32))
                }
                _ => {
                    eprintln!("{w}: give an amount in dollars, like totalizer:1250.50");
                    return Err(2);
                }
            },
            w if w.starts_with("callhome:") => {
                let mut parts = w[9..].splitn(2, ':');
                let number = parts.next().unwrap_or("").to_string();
                let alarms = match parse_alarm_list(parts.next().unwrap_or("")) {
                    Ok(a) => a,
                    Err(e) => {
                        eprintln!("{w}: {e}");
                        return Err(2);
                    }
                };
                if let Err(e) = host_number_field(&number) {
                    eprintln!("{w}: {e}");
                    return Err(2);
                }
                ops.push(Op::SetCallHome { number, alarms });
            }
            "versions" => ops.push(Op::Versions),
            "status" => ops.push(Op::Status),
            "counters" => ops.push(Op::Counters),
            "smdr" => ops.push(Op::Smdr),
            "clock" => ops.push(Op::GetTime),
            "setclock" => ops.push(Op::SetTime),
            w if w.starts_with("speed:") => {
                // a PNM .S94 file, or a list like speed:20=5551234,21=*12#
                let arg = &w[6..];
                let bytes = if arg.contains('=') {
                    let mut entries = Vec::new();
                    for item in arg.split(',') {
                        let (code, num) = item.split_once('=').unwrap_or((item, ""));
                        match (speed_code(code), speed_digits(num)) {
                            (Some(c), Ok(d)) => entries.push((c, d)),
                            (None, _) => eprintln!("ignoring speed dial code {code} (codes are 20 to 69)"),
                            (_, Err(e)) => eprintln!("ignoring speed dial {code}: {e}"),
                        }
                    }
                    speed_dial_file(&entries)
                } else {
                    match std::fs::read(arg) {
                        Ok(b) => b,
                        Err(e) => {
                            eprintln!("can't read {arg}: {e}");
                            return Err(2);
                        }
                    }
                };
                ops.push(Op::SendSpeedDial {
                    name: arg.to_string(),
                    bytes,
                });
                ops.push(Op::Store);
            }
            "ram" => ops.push(Op::RamImage),
            "store" => ops.push(Op::Store),
            w if w.starts_with("raw:") => {
                if let Ok(c) = u8::from_str_radix(&w[4..], 16) {
                    ops.push(Op::Raw(c));
                }
            }
            w if w.starts_with("program:") => match std::fs::read(&w[8..]) {
                Ok(bytes) => {
                    match program_info(&bytes) {
                        Ok(i) => {
                            println!(
                                "program file: model {} version {}{}",
                                i.model_code,
                                i.version,
                                i.program_text.map(|t| format!(", program \"{t}\"")).unwrap_or_default()
                            );
                            for warn in &i.warnings {
                                println!("warning: {warn}");
                            }
                            if !i.problems.is_empty() {
                                eprintln!("{}: the phone would refuse it: {}", &w[8..], i.problems.join("; "));
                                return Err(2);
                            }
                        }
                        Err(e) => {
                            eprintln!("{}: {e}", &w[8..]);
                            return Err(2);
                        }
                    }
                    if !ops.iter().any(|o| matches!(o, Op::Versions)) {
                        ops.insert(0, Op::Versions);
                    }
                    ops.push(Op::SendProgram {
                        name: w[8..].to_string(),
                        bytes,
                        phone_version: String::new(),
                    })
                }
                Err(e) => {
                    eprintln!("can't read {}: {e}", &w[8..]);
                    return Err(2);
                }
            },
            w if w.starts_with("voice:") => match std::fs::read(&w[6..]) {
                Ok(bytes) => {
                    match memory_file_info(&bytes) {
                        Ok(i) => {
                            println!("voice file: {}", i.summary());
                            for warn in &i.warnings {
                                println!("warning: {warn}");
                            }
                            if !i.problems.is_empty() {
                                eprintln!("{}: not sent: {}", &w[6..], i.problems.join("; "));
                                return Err(2);
                            }
                        }
                        Err(e) => {
                            eprintln!("{}: {e}", &w[6..]);
                            return Err(2);
                        }
                    }
                    ops.push(Op::SendVoice {
                        name: w[6..].to_string(),
                        bytes,
                    })
                }
                Err(e) => {
                    eprintln!("can't read {}: {e}", &w[6..]);
                    return Err(2);
                }
            },
            w if w.starts_with("rates:") => match std::fs::read(&w[6..]) {
                Ok(bytes) => ops.push(Op::SendRates {
                    name: w[6..].to_string(),
                    bytes,
                }),
                Err(e) => {
                    eprintln!("can't read {}: {e}", &w[6..]);
                    return Err(2);
                }
            },
            other => eprintln!("ignoring {other}"),
        }
    }
    if ops.is_empty() {
        ops = vec![Op::Versions, Op::Status, Op::Counters];
    }
    Ok(ops)
}

/// Place one call and print what happens.
fn cli_run(setup: CallSetup, ops: Vec<Op>) -> Option<Report> {
    let (tx, rx) = std::sync::mpsc::channel();
    spawn_call(setup, ops, tx, Arc::new(AtomicBool::new(false)));
    cli_print(rx)
}

/// Print a call's events and what it brought back.
fn cli_print(rx: std::sync::mpsc::Receiver<LinkEvent>) -> Option<Report> {
    for ev in rx {
        match ev {
            LinkEvent::Log(l) => println!("{l}"),
            LinkEvent::Status(s) => println!("          [{s}]"),
            LinkEvent::Done(r) => {
                println!("RESULT: {}", r.result);
                if let Some(id) = &r.caller_id {
                    println!(
                        "called home: station id {id}{}",
                        r.caller_ani
                            .as_ref()
                            .map(|a| format!(", phone {a}"))
                            .unwrap_or_else(|| " (not a saved phone)".into())
                    );
                }
                if let Some(v) = &r.versions {
                    println!(
                        "versions: program {} chip {} serial {} model {}",
                        v.program, v.chip, v.serial, v.model_code
                    );
                }
                if let Some(s) = &r.status {
                    println!(
                        "status: cashbox ${:.2} last ${:.2} totalizer ${:.2} alarms {:?} clock {}",
                        s.cashbox, s.last_collected, s.totalizer, s.alarms, s.clock
                    );
                }
                if let Some(c) = &r.counters {
                    println!(
                        "call counts (local, other coin, 0+, 0-, dial around, debit, dataport, other): {:?}",
                        counter_categories(c)
                    );
                }
                if let Some(c) = &r.clock {
                    println!("phone clock: {c}{}", if r.clock_set { " (set)" } else { "" });
                }
                if let Some(v) = r.totalizer_set {
                    println!("totalizer set: ${v:.2}");
                }
                if let Some(t) = &r.line_test {
                    println!("line test: {t}");
                }
                if r.alarms_cleared {
                    println!("alarms cleared");
                }
                if let Some(n) = &r.rates_sent {
                    println!("rates sent: {n}");
                }
                if let Some(n) = &r.speed_dial_sent {
                    println!("speed dials sent: {n}");
                }
                if let Some(n) = &r.program_sent {
                    println!("program sent: {n}");
                }
                if let Some(n) = &r.voice_sent {
                    println!("voice file sent: {n}");
                }
                if let Some((n, a)) = &r.call_home_set {
                    println!("calls home to {n} on alarms {a:?}");
                }
                if let Some(s) = r.stored {
                    println!("stored in EEPROM: {}", if s { "yes" } else { "no (0C)" });
                }
                if r.smdr_done {
                    // the phone erases them once they're read, so show every one
                    println!("SMDR records: {}", r.smdr.len());
                    for c in &r.smdr {
                        println!(
                            "  {}  {}  {} s  ${:.2}  {} (type {})",
                            c.date,
                            c.dialed,
                            c.duration_secs,
                            c.price as f64 / 100.0,
                            record_type_name(c.call_type, &c.dialed),
                            c.call_type
                        );
                    }
                }
                if let Some(b) = &r.ram_image {
                    println!("data block: {} bytes", b.len());
                }
                for (c, b) in &r.raw {
                    println!("command {c:02X} answered: {}", hex(b));
                }
                return Some(*r);
            }
        }
    }
    None
}

/// `--program-info FILE...`: check program (.V94) files the way the phone will, without a call.
/// Exit code 0 when every file can be sent, 1 otherwise.
pub fn cli_program_info(files: &[String]) -> i32 {
    if files.is_empty() {
        eprintln!("usage: --program-info <file.V94>...");
        return 2;
    }
    let mut code = 0;
    for path in files {
        println!("{path}");
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                println!("  can't read it: {e}");
                code = 1;
                continue;
            }
        };
        match program_info(&bytes) {
            Err(e) => {
                println!("  not sendable: {e}");
                code = 1;
            }
            Ok(i) => {
                let (how, secs) = program_download_plan(&bytes);
                println!(
                    "  model {} version {}, {} bytes, {} unpacked; sent {how} (about {} min at 1200 bit/s)",
                    i.model_code,
                    i.version,
                    bytes.len(),
                    i.unpacked_len,
                    secs.div_ceil(60)
                );
                if let Some(t) = &i.program_text {
                    println!("  program inside: \"{t}\"");
                }
                println!(
                    "  loader: {}",
                    if i.in_pieces {
                        "stand-in (emulator / ELCOMPILER); the app sends its own receiver in its place"
                    } else if i.stand_in_loader {
                        "stand-in (emulator / ELCOMPILER)"
                    } else {
                        "other (Elcotel's own?)"
                    }
                );
                for w in &i.warnings {
                    println!("  warning: {w}");
                }
                for p in &i.problems {
                    println!("  problem: {p}");
                }
                if i.problems.is_empty() {
                    println!("  OK: the phone should take it");
                } else {
                    code = 1;
                }
            }
        }
    }
    code
}

/// Serial ports this computer has.
pub fn serial_ports() -> Vec<String> {
    serialport::available_ports()
        .map(|v| v.into_iter().map(|p| p.port_name).collect())
        .unwrap_or_default()
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// A pretend modem + Series 5 phone that follows the protocol above.
    struct FakePhone {
        inbox: Vec<u8>,
        out: Arc<Mutex<VecDeque<u8>>>,
        connected: bool,
        logged_on: bool,
        pwd_cmd: bool,
        expect_frame: Option<&'static str>,
        station: Vec<u8>,
        pub received_blocks: Arc<Mutex<Vec<Vec<u8>>>>,
        smdr_left: usize,
        /// The phone's clock: minute, hour, weekday, day, month, year (BCD).
        clock: [u8; 6],
        totalizer: u32,
        /// Replies still to spoil: (command, "lost byte" | "bad sum" | "nak").
        spoil: Vec<(u8, &'static str)>,
        /// Command bytes as they came.
        commands: Vec<u8>,
        /// Bytes still to lose on the way to the phone: (frame number from 0, offset in it).
        lose: Vec<(usize, usize)>,
        frames: usize,
        /// The app's receiver runs (after its block arrived), taking packets.
        receiving: bool,
        /// The program memory (20000-27FFF), kept from call to call.
        memory: Vec<u8>,
        /// Packets to the receiver so far, and how many were writes.
        pieces: usize,
        writes: usize,
        /// Packets still to spoil on the way: (packet number from 0, "damaged" | "lost").
        spoil_pieces: Vec<(usize, &'static str)>,
        /// The phone calls the PC (call home): the PC's modem rings and the PC answers.
        calling_home: bool,
        /// Questions (02 03) to leave unanswered first, as the phone can right after the carrier.
        home_ignore: usize,
        /// The call-home logon is done (07 sent).
        home_done: bool,
    }

    impl FakePhone {
        fn reply(&self, b: &[u8]) {
            self.out.lock().unwrap().extend(b.iter().copied());
        }
        fn framed(&self, data: &[u8]) {
            let mut v = vec![ACK];
            v.extend(frame(data));
            self.reply(&v);
        }
        fn take_frame(&mut self) -> Option<Vec<u8>> {
            if self.inbox.len() < 3 {
                return None;
            }
            let len = self.inbox[0] as usize | (self.inbox[1] as usize) << 8;
            if self.inbox.len() < len + 3 {
                return None;
            }
            let d = self.inbox[2..2 + len].to_vec();
            let sum = self.inbox[2 + len];
            self.inbox.drain(..len + 3);
            if sum != d.iter().fold(0u8, |s, b| s.wrapping_add(*b)) {
                self.expect_frame = Some("damaged");
                return None;
            }
            Some(d)
        }
        fn process(&mut self) {
            loop {
                if !self.connected {
                    let text = String::from_utf8_lossy(&self.inbox).to_string();
                    if let Some(p) = text.find('\r') {
                        let line = text[..p].trim().to_string();
                        self.inbox.drain(..=p);
                        if line.starts_with("ATD") && !self.calling_home {
                            self.connected = true;
                            self.reply(b"\r\nCONNECT 1200\r\n");
                        } else if line == "ATA" && self.calling_home {
                            // the phone originates at 300 bit/s (Bell 103)
                            self.connected = true;
                            self.reply(b"\r\nCONNECT 300\r\n");
                        } else if line == "ATS0=0" && self.calling_home {
                            self.reply(b"\r\nOK\r\n\r\nRING\r\n");
                        } else {
                            self.reply(b"\r\nOK\r\n");
                        }
                        continue;
                    }
                    return;
                }
                if self.receiving {
                    let mut pkt = std::mem::take(&mut self.inbox);
                    if pkt.starts_with(b"+++") {
                        self.receiving = false;
                        self.connected = false;
                        self.logged_on = false;
                        self.pwd_cmd = false;
                        self.reply(b"\r\nOK\r\n");
                        return;
                    }
                    let n = self.pieces;
                    self.pieces += 1;
                    if let Some(i) = self.spoil_pieces.iter().position(|s| s.0 == n) {
                        match self.spoil_pieces.remove(i).1 {
                            "lost" => return,
                            _ => pkt[1] ^= 0x10,
                        }
                    }
                    if pkt.len() < 3 {
                        return;
                    }
                    let (body, c) = pkt.split_at(pkt.len() - 2);
                    if crc16(body).to_be_bytes() != c {
                        self.reply(&[NAK, NAK]);
                        return;
                    }
                    let ack = [ACK, c[0], c[1]];
                    let off = body
                        .get(1..3)
                        .map(|o| o[0] as usize | (o[1] as usize) << 8)
                        .unwrap_or(0);
                    match body[0] {
                        b'W' => {
                            let d = unpack_body(&body[3..]);
                            self.memory[off..off + d.len()].copy_from_slice(&d);
                            self.writes += 1;
                            self.reply(&ack);
                        }
                        b'C' => {
                            let len = body[3] as usize | (body[4] as usize) << 8;
                            self.reply(&ack);
                            self.reply(&crc16(&self.memory[off..off + len]).to_be_bytes());
                        }
                        b'E' => {
                            // the phone restarts: the call is over for it
                            self.reply(&ack);
                            self.receiving = false;
                            self.logged_on = false;
                            self.pwd_cmd = false;
                        }
                        _ => self.reply(&[NAK, NAK]),
                    }
                    return;
                }
                if let Some(kind) = self.expect_frame {
                    if kind == "damaged" {
                        // only hanging up gets it out of this
                        if self.inbox.ends_with(b"+++") {
                            self.inbox.clear();
                            self.expect_frame = None;
                            self.connected = false;
                            self.logged_on = false;
                            self.pwd_cmd = false;
                            self.reply(b"\r\nOK\r\n");
                        }
                        return;
                    }
                    let Some(d) = self.take_frame() else { return };
                    self.expect_frame = None;
                    match kind {
                        "pwd" => {
                            // ANI(7) 01 clock(6) enc(len) enc(8) enc(sum)
                            let ok = d.len() == 7 + 1 + 6 + 1 + 8 + 1 && d[14] == enc(4) && d[15] == enc(b'1');
                            self.reply(&[if ok { ACK } else { NAK }]);
                            self.logged_on = ok;
                            if ok && d[7] & LOGON_SET_CLOCK != 0 {
                                self.clock.copy_from_slice(&d[8..14]);
                            }
                        }
                        "block" => {
                            let refused = d.len() > 5 && d[2] == 1 && d[5] == 0x80;
                            let u = unpack_body(&d);
                            let receiver = u.len() > PROGRAM_FIRST_PART
                                && u[0x100..].starts_with(&RECEIVER)
                                && RECEIVER[4..].iter().fold(0u16, |a, b| a.wrapping_add(*b as u16))
                                    == u16::from_le_bytes([RECEIVER[2], RECEIVER[3]]);
                            self.received_blocks.lock().unwrap().push(d);
                            if receiver {
                                self.receiving = true;
                                self.reply(&[ACK, 0x52, 0x58]);
                            } else {
                                self.reply(&[if refused { BAD_HEADER } else { ACK }]);
                            }
                        }
                        "totalizer" => {
                            self.totalizer = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
                            self.reply(&[ACK]);
                        }
                        "time" => self.reply(&[if d.len() == 6 { ACK } else { NAK }]),
                        _ => {}
                    }
                    continue;
                }
                if self.inbox.first() == Some(&b'+') {
                    self.inbox.clear();
                    self.connected = false;
                    self.reply(b"\r\nOK\r\n");
                    return;
                }
                let Some(e) = self.inbox.iter().position(|b| *b == ETX) else {
                    return;
                };
                let msg: Vec<u8> = self.inbox.drain(..=e).collect();
                if self.calling_home && !self.home_done {
                    // routine 9F28: 02 03 asks who is calling; the host sends the answer back
                    let mut me = vec![ACK, STX];
                    me.extend_from_slice(&self.station);
                    me.push(ETX);
                    if msg == [STX, ETX] {
                        if self.home_ignore > 0 {
                            self.home_ignore -= 1;
                        } else {
                            self.reply(&me);
                        }
                    } else if msg == me {
                        self.reply(&[LOGON_OK]);
                        self.home_done = true;
                        self.pwd_cmd = true;
                    }
                    continue;
                }
                if msg.first() != Some(&STX) {
                    continue;
                }
                let body = &msg[1..msg.len() - 1];
                if body.len() == 1 {
                    self.commands.push(body[0]);
                }
                if let Some(i) = self.spoil.iter().position(|s| body == [s.0]) {
                    // a block that doesn't arrive whole is still gone from the phone's side
                    if body == [0x44] {
                        self.smdr_left = self.smdr_left.saturating_sub(1);
                    }
                    match self.spoil.remove(i).1 {
                        "lost byte" => self.reply(&[ACK, 4, 0, 1, 2, 3, 10]),
                        "bad sum" => self.reply(&[ACK, 2, 0, 1, 2, 99]),
                        _ => self.reply(&[NAK]),
                    }
                    continue;
                }
                if !self.logged_on && !self.pwd_cmd {
                    if body == self.station.as_slice() {
                        self.reply(&[LOGON_OK]);
                        self.pwd_cmd = true;
                    }
                    continue;
                }
                match body.first().copied() {
                    Some(0x90) => {
                        self.reply(&[ACK]);
                        self.expect_frame = Some("pwd");
                    }
                    Some(0xA3) => {
                        self.reply(&[ACK]);
                        self.expect_frame = Some("block");
                    }
                    Some(0x29) => self.reply(&[ACK, STORED]),
                    Some(0x08) => self.reply(&[ACK]),
                    Some(0x01) => {}
                    Some(0x40) => {
                        // versions
                        self.framed(&[5, 4, 4, 0x12, 0x34, 0x56, 0x78, 0x90, 0, 1, 2, 3, 0, 0, 1]);
                    }
                    Some(0x41 | 0xA0) => {
                        let mut d = vec![0u8; 48];
                        d[0] = 100; // $5.00 cashbox
                        d[2] = 40; // $2.00 last
                        d[4 + 3] = 1; // alarm 3
                        d[36..42].copy_from_slice(&[0x30, 0x14, 3, 0x17, 0x11, 0x26]);
                        d[44..48].copy_from_slice(&self.totalizer.to_le_bytes());
                        self.framed(&d);
                    }
                    Some(0x42) => {
                        let mut d = vec![0u8; 202];
                        d[2 * 4] = 7; // counter 5 = local coin
                        d[2 * 98] = 2; // counter 99 = dataport
                        self.framed(&d);
                    }
                    Some(0x43) => {
                        self.smdr_left = 2;
                        self.framed(&[0u8; 30])
                    }
                    Some(0x91) => {
                        self.reply(&[ACK]);
                        self.expect_frame = Some("totalizer");
                    }
                    Some(0x28) => self.framed(&[0u8; 48]),
                    Some(0x44) => {
                        if self.smdr_left > 0 {
                            self.smdr_left -= 1;
                            let mut r = vec![0u8; 64];
                            for i in (12..20).chain(47..57) {
                                r[i] = 0xFF;
                            }
                            r[12] = 0x55;
                            r[13] = 0x51;
                            r[14] = 0x21;
                            r[15] = 0x2F;
                            r[20] = 0x11;
                            r[21] = 0x17;
                            r[22] = 0x09;
                            r[23] = 0x05;
                            r[46] = 0x26;
                            r[25] = 60;
                            r[27] = 50;
                            r[29] = 5;
                            self.framed(&r);
                        } else {
                            self.reply(&[0x04]);
                        }
                    }
                    Some(0x45) => {
                        self.reply(&[ACK]);
                        self.expect_frame = Some("time");
                    }
                    Some(0x46) => {
                        // clock: seconds (00 after a set), then the six bytes
                        let mut d = vec![0u8];
                        d.extend_from_slice(&self.clock);
                        self.framed(&d);
                    }
                    _ => self.reply(&[NAK]),
                }
            }
        }
    }

    struct FakeWire(Arc<Mutex<FakePhone>>);
    impl Wire for FakeWire {
        fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            let mut p = self.0.lock().unwrap();
            let mut bytes = bytes.to_vec();
            if p.expect_frame.is_some() && bytes.len() > 3 {
                let n = p.frames;
                p.frames += 1;
                // the last one first, so the offsets stay right
                for (_, at) in p.lose.iter().filter(|l| l.0 == n).rev() {
                    bytes.remove(*at);
                }
            }
            p.inbox.extend_from_slice(&bytes);
            p.process();
            Ok(())
        }
        fn recv(&mut self, _wait: Duration) -> std::io::Result<Vec<u8>> {
            let p = self.0.lock().unwrap();
            let mut o = p.out.lock().unwrap();
            Ok(o.drain(..).collect())
        }
    }

    fn setup() -> CallSetup {
        CallSetup {
            connection: Connection::Tcp,
            sip: Err("not used".into()),
            serial_port: String::new(),
            baud: 1200,
            tcp_addr: String::new(),
            init: vec!["ATZ".into()],
            dial_command: "ATDT".into(),
            target: "5551234".into(),
            connect_timeout: 20,
            station_id: "100217".into(),
            password: "1234".into(),
            ani: "217-555-2011".into(),
            set_clock: true,
            codes: PnmCodes {
                versions: Some(0x40),
                status: Some(0x41),
                counters: Some(0x42),
                smdr_header: Some(0x43),
                smdr_block: Some(0x44),
                set_time: Some(0x45),
                get_time: Some(0x46),
                ..Default::default()
            },
        }
    }

    #[allow(clippy::type_complexity)]
    fn fake(station: &str) -> (Arc<Mutex<FakePhone>>, Arc<Mutex<Vec<Vec<u8>>>>) {
        let blocks = Arc::new(Mutex::new(Vec::new()));
        let p = FakePhone {
            inbox: Vec::new(),
            out: Arc::new(Mutex::new(VecDeque::new())),
            connected: false,
            logged_on: false,
            pwd_cmd: false,
            expect_frame: None,
            station: logon_message(station)[1..logon_message(station).len() - 1].to_vec(),
            received_blocks: blocks.clone(),
            smdr_left: 2,
            clock: [0x00, 0x08, 2, 0x06, 0x01, 0x20], // 2020-01-06 08:00
            totalizer: 10000,                         // $500
            spoil: Vec::new(),
            commands: Vec::new(),
            lose: Vec::new(),
            frames: 0,
            receiving: false,
            memory: vec![0xFF; 0x8000],
            pieces: 0,
            writes: 0,
            spoil_pieces: Vec::new(),
            calling_home: false,
            home_ignore: 0,
            home_done: false,
        };
        (Arc::new(Mutex::new(p)), blocks)
    }

    #[test]
    fn password_frame_matches_pnm() {
        let t = chrono::NaiveDate::from_ymd_opt(2026, 11, 17)
            .unwrap()
            .and_hms_opt(14, 30, 0)
            .unwrap();
        let f = password_frame("2175552011", "1234", t, LOGON_SET_CLOCK);
        // len 24, ANI 5552011, 01, clock, enc(4), enc('1'..'4'), 4 x enc(0), enc(sum), sum
        assert_eq!(f[0], 24);
        assert_eq!(f[1], 0);
        assert_eq!(&f[2..9], &[5, 5, 5, 2, 0, 1, 1]);
        assert_eq!(f[9], 1);
        assert_eq!(&f[10..16], &[0x30, 0x14, 3, 0x17, 0x11, 0x26]);
        assert_eq!(f[16], enc(4));
        assert_eq!(enc(0), 0xFF >> 1 | 0x80); // 255 rotated
        let sum: u32 = f[2..26].iter().map(|b| *b as u32).sum();
        assert_eq!(f[26], (sum % 256) as u8);
    }

    #[test]
    fn call_home_answers_are_read() {
        // as the 05.04.04 firmware answered in the emulator (station id 9999)
        let (at, id) = call_home_answer(&[0x00, ACK, STX, 9, 9, 9, 9, ETX]).unwrap();
        assert_eq!((at, id.as_str()), (1..8, "9999"));
        // a digit 3 is the end mark's byte: the frame runs to the last one
        assert_eq!(call_home_answer(&[ACK, STX, 1, 3, 3, 7, ETX]).unwrap().1, "1337");
        // a 10-digit id, packed as logon_message packs it
        let mut b = vec![ACK];
        b.extend(logon_message("2175552011"));
        assert_eq!(call_home_answer(&b).unwrap().1, "2175552011");
        assert!(call_home_answer(&[ACK, STX, ETX]).is_none());
        assert!(call_home_answer(&[ACK, STX, 9, 9]).is_none());
        assert!(call_home_answer(&[STX, 9, 9, ETX]).is_none());
        assert!(same_station("0100217", "100217"));
        assert!(same_station("0", "000"));
        assert!(!same_station("9999", "99990"));
        assert!(!same_station("", ""));
    }

    fn home_phones() -> Vec<HomePhone> {
        vec![
            HomePhone {
                station_id: "555".into(),
                ani: "217-555-0000".into(),
                password: "9999".into(),
                ops: vec![],
            },
            HomePhone {
                station_id: "0100217".into(),
                ani: "217-555-2011".into(),
                password: "1234".into(),
                ops: vec![Op::Status, Op::Counters],
            },
        ]
    }

    #[test]
    fn a_phone_that_calls_home_is_answered_and_known_by_its_station_id() {
        let (p, _) = fake("100217");
        p.lock().unwrap().calling_home = true;
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.answer(&setup(), &home_phones());
        assert_eq!(rep.result, "Completed", "{:#?}", s.log);
        assert_eq!(rep.caller_id.as_deref(), Some("100217"));
        assert_eq!(rep.caller_ani.as_deref(), Some("217-555-2011"));
        assert!(rep.connected && rep.logged_on);
        assert_eq!(rep.status.unwrap().alarms, vec![3]);
        assert!(rep.counters.is_some());
        assert!(s.log.iter().any(|l| l.contains("PC -> modem: ATA")));
        assert!(
            !s.log.iter().any(|l| l.contains("ATD")),
            "a call home is answered, not dialed"
        );
        // it asked who was calling, then sent the answer back
        assert!(s.log.iter().any(|l| l.contains("PC -> phone: 02 03")));
        assert!(s
            .log
            .iter()
            .any(|l| l.contains("PC -> phone: 06 02 01 00 00 02 01 07 03")));
        // the password message is never shown
        assert!(!s.log.iter().any(|l| l.contains("PC -> phone: 18 00")));
    }

    #[test]
    fn a_phone_that_misses_the_first_question_is_asked_again() {
        let (p, _) = fake("100217");
        p.lock().unwrap().calling_home = true;
        p.lock().unwrap().home_ignore = 1;
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.answer(&setup(), &home_phones());
        assert_eq!(rep.result, "Completed", "{:#?}", s.log);
        assert_eq!(s.log.iter().filter(|l| l.contains("PC -> phone: 02 03")).count(), 2);
    }

    #[test]
    fn an_unknown_phone_calling_home_is_not_logged_on() {
        let (p, _) = fake("100217");
        p.lock().unwrap().calling_home = true;
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.answer(&setup(), &home_phones()[..1]);
        assert!(
            rep.result.contains("no saved phone has that Phone ID"),
            "{}",
            rep.result
        );
        assert_eq!(rep.caller_id.as_deref(), Some("100217"));
        assert!(rep.caller_ani.is_none() && !rep.logged_on);
        assert!(!s.log.iter().any(|l| l.contains("password message")));
    }

    #[test]
    fn the_sip_modem_waits_for_calls_home_with_an_account() {
        let mut st = setup();
        assert!(answer_refusal(&st).is_none());
        st.connection = Connection::Sip;
        st.sip = Err("no account".into());
        assert!(answer_refusal(&st).is_some());
        st.sip = Ok(crate::sip::SipConfig {
            server: "sip.example.com".into(),
            user: "1000".into(),
            ..Default::default()
        });
        assert!(answer_refusal(&st).is_none());
    }

    #[test]
    fn set_call_home_writes_the_host_number_and_alarm_bits() {
        assert_eq!(
            host_number_field("555-000-1234").unwrap()[..11],
            [10, 5, 5, 5, 0, 0, 0, 1, 2, 3, 4]
        );
        assert!(host_number_field("").is_err());
        assert!(host_number_field("1234567890123456").is_err());
        assert_eq!(call_home_bits(&[3, 4, 8, 9, 40]), [0x8C, 0x01, 0, 0, 0x80]);
        assert_eq!(parse_alarm_list(" ").unwrap(), DEFAULT_CALL_HOME_ALARMS);
        assert_eq!(parse_alarm_list("8, 3 3").unwrap(), vec![3, 8]);
        assert!(parse_alarm_list("41").is_err());
        assert_eq!(
            &memory_write_file(HOST_NUMBER_AT, &[1, 2, 3])[..6],
            &[0x84, 0x19, 3, 0, 3, 0]
        );
        let (p, blocks) = fake("100217");
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let ops = [Op::SetCallHome {
            number: "5550001234".into(),
            alarms: vec![3, 4],
        }];
        let rep = s.call(&setup(), &ops);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(rep.call_home_set, Some(("5550001234".into(), vec![3, 4])));
        let b = blocks.lock().unwrap();
        let headers: Vec<&Vec<u8>> = b.iter().filter(|x| x.len() == SPEED_HEADER_LEN).collect();
        assert_eq!(headers.len(), 2);
        assert_eq!(&headers[0][..2], &[0x84, 0x19]);
        assert_eq!(&headers[1][..2], &[0xC5, 0x1A]);
    }

    /// The status reply the stock 5.4.4 firmware gave (command 20) on a factory-fresh board:
    /// alarm bytes 4 and 10 set, which the Elcotel table names "program running from ROM"
    /// (every start-up) and "bad rates (factory options restored)".
    #[test]
    fn factory_status_reports_alarms_4_and_10() {
        let mut d = vec![0u8; 48];
        d[4 + 4] = 1;
        d[4 + 10] = 1;
        let st = decode_status(&d).unwrap();
        assert_eq!(st.alarms, vec![4, 10]);
        assert_eq!(crate::model::alarm_name(10), "Bad rates (factory options restored)");
        assert_eq!(crate::model::STARTUP_ALARM, 4);
        let text = crate::model::alarm_text(7);
        assert_eq!(crate::model::alarm_number(&text), Some(7));
        assert!(crate::model::alarm_trigger(7).is_some());
        assert_eq!(crate::model::alarm_number("Coin box full"), None);
    }

    #[test]
    fn call_types_use_pnm_groups() {
        assert_eq!(call_type_name(5), "Local Coin");
        assert_eq!(call_type_name(44), "Zero Plus");
        assert_eq!(call_type_name(11), "Dial Around");
        assert_eq!(call_type_name(21), "Call Home");
        assert_eq!(call_type_name(200), "Other");
        assert_eq!(record_type_name(200, "18008778000"), "Dial Around");
        assert_eq!(record_type_name(200, "5551212"), "Other");
        assert_eq!(record_type_name(5, "9501002"), "Local Coin");
        // every call type falls in exactly the group its counter is summed into
        let mut counters = vec![0u32; 101];
        counters[44 - 1] = 3;
        counters[11 - 1] = 2;
        let cats = counter_categories(&counters);
        assert_eq!(cats[2], 3); // zero plus
        assert_eq!(cats[4], 2); // dial around
    }

    #[test]
    fn logon_encodes_digits() {
        assert_eq!(logon_message("217"), vec![2, 0, 2, 1, 7, 3]);
        assert_eq!(logon_message("100217"), vec![2, 1, 0, 0, 2, 1, 7, 3]);
        assert_eq!(logon_message("5175551234").len(), 7);
    }

    #[test]
    fn full_call_against_a_pretend_phone() {
        let (p, blocks) = fake("100217");
        let mut file = vec![0u8; RATE_BODY_START];
        file.extend((0..1500u32).map(|i| (i % 250 + 1) as u8));
        let ops = vec![
            Op::Versions,
            Op::Status,
            Op::Counters,
            Op::Smdr,
            Op::SetTime,
            Op::SendRates {
                name: "TEST".into(),
                bytes: file,
            },
            Op::Store,
        ];
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &ops);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert!(rep.logged_on);
        let v = rep.versions.unwrap();
        assert_eq!(v.program, "05.04.04");
        assert_eq!(v.serial, "1234567890");
        let st = rep.status.unwrap();
        assert!((st.cashbox - 5.0).abs() < 1e-9);
        assert!((st.totalizer - 500.0).abs() < 1e-9);
        assert_eq!(st.alarms, vec![3]);
        assert_eq!(st.clock, "2026-11-17 14:30");
        let cats = counter_categories(&rep.counters.unwrap());
        assert_eq!(cats[0], 7);
        assert_eq!(cats[6], 2);
        assert_eq!(rep.smdr.len(), 2);
        assert_eq!(rep.smdr[0].dialed, "5551212");
        assert_eq!(rep.smdr[0].date, "2026-11-17 09:05");
        assert!(rep.clock_set);
        assert_eq!(rep.rates_sent.as_deref(), Some("TEST"));
        assert_eq!(rep.stored, Some(true));
        let b = blocks.lock().unwrap();
        // header + 2 body blocks
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].len(), 52);
        assert!(b[2].ends_with(&[0, 0]));
    }

    /// What happened on the first call to a real phone: a byte of a reply got lost on the line.
    #[test]
    fn damaged_replies_are_asked_for_again() {
        let (p, _) = fake("100217");
        p.lock().unwrap().spoil = vec![
            (0x40, "nak"),
            (0xA0, "bad sum"),
            (0x42, "lost byte"),
            (0x42, "bad sum"),
            (0x44, "lost byte"),
        ];
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &[Op::Versions, Op::Status, Op::Counters, Op::Smdr]);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(rep.versions.unwrap().program, "05.04.04");
        assert_eq!(rep.status.unwrap().alarms, vec![3]);
        assert_eq!(counter_categories(&rep.counters.unwrap())[0], 7);
        assert_eq!(rep.smdr.len(), 2, "no record missing or twice: {}", s.log.join("\n"));
        // the status that clears the alarms was asked only after they were safely here
        let cmds = &p.lock().unwrap().commands;
        let first = cmds.iter().position(|c| *c == 0x41).unwrap();
        assert_eq!(cmds[..first].iter().filter(|c| **c == 0xA0).count(), 2);
    }

    /// The real phone's first two program downloads: the file header arrived damaged and the
    /// phone went silent. The call must end soon and be worth a redial, which then succeeds.
    #[test]
    fn a_download_that_arrives_damaged_is_worth_a_redial() {
        let (p, blocks) = fake("100217");
        // frame 0 is the password, 1 the header, 2 and 3 the blocks
        p.lock().unwrap().lose = vec![(2, 7)];
        let mut file = vec![0u8; RATE_BODY_START];
        file.extend((0..1500u32).map(|i| (i % 250 + 1) as u8));
        let want = rate_blocks(&file);
        let op = Op::SendRates {
            name: "TEST".into(),
            bytes: file,
        };
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), std::slice::from_ref(&op));
        assert!(rep.result.contains("damaged"), "{}", rep.result);
        assert!(rep.worth_redialing && rep.rates_sent.is_none());
        blocks.lock().unwrap().clear();
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &[op]);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(blocks.lock().unwrap()[1..], want[..]);
    }

    #[test]
    fn line_test_counts_whole_frames() {
        for (lose, says) in [
            (vec![], "all 10 frames (50 seconds of data) arrived whole"),
            (
                vec![(3, 300)],
                "2 frames (10 seconds of data) arrived whole, then one arrived damaged",
            ),
        ] {
            let (p, _) = fake("100217");
            p.lock().unwrap().lose = lose;
            let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
            let rep = s.call(&setup(), &[Op::LineTest]);
            assert_eq!(rep.line_test.as_deref(), Some(says), "{}", s.log.join("\n"));
        }
    }
    #[test]
    fn a_reply_that_never_comes_whole_is_worth_a_redial() {
        let (p, _) = fake("100217");
        p.lock().unwrap().spoil = vec![(0x42, "bad sum"); 3];
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &[Op::Versions, Op::Counters]);
        assert!(rep.result.contains("damaged"), "{}", rep.result);
        assert!(rep.worth_redialing);
        assert!(rep.versions.is_some(), "what came before is kept");
    }

    #[test]
    fn totalizer_and_alarms() {
        let (p, _) = fake("100217");
        p.lock().unwrap().totalizer = 0xC71E_A8F1; // what the real phone's memory held
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &[Op::Status]);
        assert!(!rep.status.unwrap().totalizer_is_set());

        let (p2, _) = fake("100217");
        let mut s = Session::new(Box::new(FakeWire(p2.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &[Op::SetTotalizer(25_010), Op::ClearAlarms]);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(p2.lock().unwrap().totalizer, 25_010);
        assert!((rep.totalizer_set.unwrap() - 1250.50).abs() < 1e-9);
        assert!(rep.alarms_cleared);
    }

    #[test]
    fn the_log_never_shows_the_password() {
        let (p, _) = fake("100217");
        let st = setup();
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        s.call(&st, &[Op::Versions]);
        let secret: Vec<String> = st.password.bytes().map(|b| format!("{:02X}", enc(b))).collect();
        assert!(!s.log.join("\n").contains(&secret.join(" ")));
        assert!(s.log.iter().any(|l| l.contains("not shown")));
    }

    #[test]
    fn failed_calls_say_why_and_whether_to_redial() {
        let (why, again) = sip_reason("SIP: calling sip:1@x\r\nSIP: call failed: 503 Service Unavailable").unwrap();
        assert!(why.contains("couldn't get through") && again, "{why}");
        let (why, again) = sip_reason("SIP: call failed: 403 Forbidden").unwrap();
        assert!(why.contains("user name and password") && !again, "{why}");
        assert!(!sip_reason("SIP: call failed: 404 Not Found").unwrap().1);
        let (why, again) = sip_reason("SIP: call failed: 503 Service Unavailable after 32 s (sip:1@x via x)").unwrap();
        assert!(why.contains("got no reply from the phone's line") && again, "{why}");
        assert!(sip_reason("OK").is_none());
    }

    #[test]
    fn wrong_password_is_reported() {
        let (p, _) = fake("100217");
        let mut st = setup();
        st.password = "9999".into();
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&st, &[Op::Status]);
        assert!(rep.connected);
        assert!(!rep.logged_on);
        assert_eq!(rep.result, "Phone did not accept password");
    }

    #[test]
    fn unknown_command_is_skipped_not_guessed() {
        let (p, _) = fake("100217");
        let mut st = setup();
        st.codes.counters = None;
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&st, &[Op::Counters]);
        assert_eq!(rep.result, "Completed");
        assert_eq!(rep.skipped.len(), 1);
        assert!(rep.counters.is_none());
    }

    /// With no separate set-clock command, the logon sets the clock (flags bit 0) and
    /// command 09 reads it back; without the flag the phone keeps its old time.
    #[test]
    fn logon_sets_the_clock_and_it_is_read_back() {
        let (p, _) = fake("100217");
        let mut st = setup();
        st.codes.set_time = None;
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&st, &[Op::SetTime]);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert!(rep.clock_set, "{}", s.log.join("\n"));
        assert!(rep.clock.unwrap().ends_with(":00"));

        let (p, _) = fake("100217");
        st.set_clock = false;
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&st, &[Op::GetTime]);
        assert_eq!(rep.clock.as_deref(), Some("2020-01-06 08:00:00"));
        assert!(!rep.clock_set);
    }

    #[test]
    fn clock_reply_has_seconds_first() {
        let t = decode_clock(&[0x42, 0x30, 0x14, 3, 0x17, 0x11, 0x26]).unwrap();
        assert_eq!(t.format("%Y-%m-%d %H:%M:%S").to_string(), "2026-11-17 14:30:42");
        // what a real Series 5 (05.09.00) answered: no seconds
        let t = decode_clock(&[0x48, 0x23, 0x04, 0x09, 0x12, 0x26]).unwrap();
        assert_eq!(t.format("%Y-%m-%d %H:%M:%S").to_string(), "2026-12-09 23:48:00");
        assert!(decode_clock(&[0x23, 0x04, 0x09, 0x12, 0x26]).is_none());
    }

    /// The .S94 layout the Elcotel Series 5 firmware takes: header 00 35 03 00 52 03, then
    /// 50 x 17 bytes for *20-*69, zero runs packed as 00 n.
    #[test]
    fn speed_dial_file_layout() {
        assert_eq!(speed_code("*20"), Some(20));
        assert_eq!(speed_code("69"), Some(69));
        assert_eq!(speed_code("1"), None);
        assert_eq!(speed_digits("(217) 555-1234").unwrap().len(), 10);
        assert!(speed_digits("555-CALL").is_err());
        assert!(speed_digits("123456789012").is_err());
        let f = speed_dial_file(&[
            (20, speed_digits("5551234").unwrap()),
            (69, speed_digits("*12#").unwrap()),
        ]);
        assert_eq!(&f[..6], &SPEED_DIAL_HEADER);
        assert!(f[6..SPEED_BODY_START].iter().all(|b| *b == 0));
        let body = unpack_body(&f[SPEED_BODY_START..]);
        assert_eq!(body.len(), 850);
        assert_eq!(&body[..17], &[7, 5, 5, 5, 1, 2, 3, 4, 0, 0, 0, 0, 244, 0, 0, 0, 1]);
        assert_eq!(&body[17..30], &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 244]);
        assert_eq!(&body[49 * 17..49 * 17 + 5], &[4, 11, 1, 2, 12]);
        assert_eq!(
            read_speed_dial_file(&f),
            vec![(20, "5551234".to_string()), (69, "*12#".to_string())]
        );
    }

    /// A program file laid out as the Elcotel emulator found the firmware wants it.
    fn sample_program(version: &[u8; 6]) -> Vec<u8> {
        let mut f = vec![0u8; SPEED_BODY_START];
        f[2] = 2;
        f[5] = 0x80;
        f[8..10].copy_from_slice(b"LP");
        f[10..16].copy_from_slice(version);
        f[16] = 0x55;
        let body: Vec<u8> = (0..PROGRAM_FIRST_PART + PROGRAM_SECOND_PART)
            .map(|i| if i % 7 == 0 { 0 } else { (i % 251) as u8 })
            .collect();
        f.extend(pack_body(&body));
        f
    }

    #[test]
    fn program_files_are_recognised() {
        let f = sample_program(b"050404");
        let i = program_info(&f).unwrap();
        assert_eq!(i.model_code, "LP");
        assert_eq!(i.version, "05.04.04");
        assert_eq!(i.unpacked_len, 0x8F00);
        assert!(i.warnings.is_empty(), "{:?}", i.warnings);
        assert!(program_info(&speed_dial_file(&[])).is_err());
        let mut rates = vec![0u8; 400];
        rates[0] = 6;
        assert!(program_info(&rates).is_err());
        assert_eq!(program_model_code("Series 5"), Some("LP"));
        assert_eq!(program_model_code("KX-5502"), Some("KX"));
        // PNM puts the phone's own version in the header for 05.01.07-05.02.02 only
        assert_eq!(&program_header(&f, "05.02.01")[10..16], b"050201");
        assert_eq!(&program_header(&f, "05.04.04")[10..16], b"050404");
        assert_eq!(&program_header(&f, "05.01.06")[10..16], b"050404");
        assert_eq!(program_header(&f, "")[16], 0x55);
    }

    /// A program with the ELCOTEL mark and a right checksum.
    fn elcompiler_image() -> Vec<u8> {
        let mut img = vec![0x11u8; 0x8000];
        img[0x98..0xA4].copy_from_slice(b"PCM 05.02.00");
        img[0xB6..0xBE].copy_from_slice(b"ELCOTEL,");
        img[0x100] = 0; // the program starts with a zero, right after the first part's zeros
        img[0x3000..0x3400].fill(0); // and has runs of zeros
        let s = img[..0x7FFE]
            .chunks(2)
            .fold(0u16, |a, w| a.wrapping_add(u16::from_le_bytes([w[0], w[1]])));
        img[0x7FFE..].copy_from_slice(&s.to_le_bytes());
        img
    }

    /// A program file with the stand-in layout and ELCOMPILER's earlier loader (goes on at
    /// A901, doesn't open the program memory), whose 4 KB first part ends inside a run of zeros.
    fn elcompiler_program() -> Vec<u8> {
        let img = elcompiler_image();
        let mut body = img[..0x100].to_vec();
        body.resize(PROGRAM_FIRST_PART, 0);
        let old = [
            0x2A, 0x2C, 0xE0, 0x7C, 0xB5, 0x28, 0x15, 0x21, 0x00, 0x04, 0x22, 0xCA, 0xF1, 0x3E, 0x08, 0xED, 0x39, 0x04,
            0xE1, 0xE1, 0xE1, 0x21, 0x01, 0xA9, 0xE5, 0xC3, 0xCE, 0x35,
        ];
        body[0x100..0x100 + old.len()].copy_from_slice(&old);
        body.extend_from_slice(&img[0x100..]);
        let mut f = vec![0u8; SPEED_BODY_START];
        f[2] = 2;
        f[5] = 0x80;
        f[8..10].copy_from_slice(b"LP");
        f[10..16].copy_from_slice(b"050200");
        f.extend(pack_body(&body));
        f
    }

    #[test]
    fn elcompiler_files_go_in_pieces_and_their_loader_is_not_used() {
        let f = elcompiler_program();
        let i = program_info(&f).unwrap();
        assert!(i.stand_in_loader && i.in_pieces);
        assert_eq!(i.program_text.as_deref(), Some("PCM 05.02.00"));
        // the flaws of the file's own loader don't matter: it isn't sent
        assert!(i.problems.is_empty(), "{:?}", i.problems);
        assert!(i.warnings.is_empty(), "{:?}", i.warnings);
        assert_eq!(program_image(&f).unwrap(), elcompiler_image());
        assert!(program_download_plan(&f).0.contains("pieces"));
        // a program that never answers calls comes with a warning
        let mut body = unpack_body(&f[SPEED_BODY_START..]);
        body[PROGRAM_FIRST_PART + 0x200..][..ELCOMPILER_START.len()].copy_from_slice(&ELCOMPILER_START);
        let mut g = f[..SPEED_BODY_START].to_vec();
        g.extend(pack_body(&body));
        assert!(program_info(&g).unwrap().warnings[0].contains("doesn't answer calls"));
        // a spoilt program would fail the phone's start-up check
        let mut bad = f.clone();
        let n = bad.len();
        bad[n - 5] ^= 0x40;
        assert!(!program_info(&bad).unwrap().problems.is_empty());
        // a file without the stand-in layout keeps its loader and goes in blocks
        let own = sample_program(b"050404");
        assert!(!program_info(&own).unwrap().in_pieces);
        assert!(program_download_plan(&own).0.contains("blocks"));
    }

    /// A 168-byte-header file whose header starts `start`, with bytes 4-5 = `len`.
    fn memory_file(start: [u8; 3], len: u16, body: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; SPEED_BODY_START];
        f[..3].copy_from_slice(&start);
        f[4..6].copy_from_slice(&len.to_le_bytes());
        f.extend_from_slice(&pack_some(body, usize::MAX).0);
        f
    }

    #[test]
    fn voice_files_go_where_their_header_says() {
        let body = [1u8, 2, 0, 0, 0, 3];
        // byte 2 = 3: bytes 0-1 are the address in the battery RAM
        let i = memory_file_info(&memory_file([0x00, 0x90, 3], 6, &body)).unwrap();
        assert_eq!((i.physical, i.len, i.body_len), (0x39000, 6, 6));
        assert!(i.problems.is_empty() && i.warnings.is_empty());
        // the event log upload's own header form: D000, bank 3
        let i = memory_file_info(&memory_file([0x00, 0xD0, 3], 6, &body)).unwrap();
        assert_eq!(i.physical, 0x3D000);
        assert!(i.warnings[0].contains("event log"));
        assert_eq!(i.purpose(), Some("the event log"));
        assert!(i.summary().contains("event log"));
        // byte 2 = 0, byte 1 >= 80: 6048, the length less the header
        let i = memory_file_info(&memory_file([0x00, 0x80, 0], 168 + 6, &body)).unwrap();
        assert_eq!((i.physical, i.len), (0x36048, 6));
        // the phone's working memory is off limits, and the length must match
        let i = memory_file_info(&memory_file([0xFE, 0xDF, 3], 6, &body)).unwrap();
        assert!(i.problems[0].contains("crash"));
        let i = memory_file_info(&memory_file([0x00, 0x90, 3], 9, &body)).unwrap();
        assert!(i.problems[0].contains("wait"));
        // other kinds, refusals, recordings and chip images
        assert!(memory_file_info(&memory_file([0x00, 0x35, 3], 6, &body))
            .unwrap_err()
            .contains("speed dial"));
        assert!(memory_file_info(&memory_file([0x00, 0x00, 2], 6, &body))
            .unwrap_err()
            .contains("program"));
        assert!(memory_file_info(&memory_file([0x00, 0x00, 1], 6, &body))
            .unwrap_err()
            .contains("1B"));
        assert!(memory_file_info(&memory_file([0x00, 0x10, 0], 6, &body))
            .unwrap_err()
            .contains("1B"));
        assert!(memory_file_info(b"RIFF....WAVEfmt ")
            .unwrap_err()
            .contains("voice EPROM"));
        assert!(memory_file_info(&vec![0u8; 0x20000]).unwrap_err().contains("chip"));
    }

    #[test]
    fn a_voice_file_goes_as_pnm_sends_it() {
        let (p, blocks) = fake("100217");
        let mut f = memory_file([0x00, 0x90, 3], 6, &[1, 2, 0, 0, 0, 3]);
        f[16] = 0x77; // PNM zeroes this header byte before sending
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let ops = [Op::SendVoice {
            name: "VOICE1".into(),
            bytes: f.clone(),
        }];
        let rep = s.call(&setup(), &ops);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(rep.voice_sent.as_deref(), Some("VOICE1"));
        let b = blocks.lock().unwrap();
        assert_eq!(b[0].len(), SPEED_HEADER_LEN);
        assert_eq!(&b[0][..6], &f[..6]);
        assert_eq!(b[0][16], 0);
        let sent: Vec<u8> = b[1..].concat();
        assert!(sent.ends_with(&[0, 0]));
        assert_eq!(&sent[..sent.len() - 2], &f[SPEED_BODY_START..]);
    }

    #[test]
    fn the_receiver_and_its_block() {
        // its self-check: the sum of the bytes from 4 on, at 2-3
        let sum = RECEIVER[4..].iter().fold(0u16, |a, b| a.wrapping_add(*b as u16));
        assert_eq!(u16::from_le_bytes([RECEIVER[2], RECEIVER[3]]), sum);
        // it starts with JR to the self-check
        assert_eq!(RECEIVER[..2], [0x18, 0x02]);
        let b = receiver_block();
        assert!(b.len() <= 1024, "{}", b.len());
        let u = unpack_body(&b);
        assert_eq!(u.len(), PROGRAM_FIRST_PART + 1);
        assert_eq!(&u[0x100..0x100 + RECEIVER.len()], &RECEIVER);
        // the first part ends on FF and the block on a second-part byte that isn't zero, so the
        // phone runs it at the end of this block; and no 00 00 ends the file
        assert_eq!(u[PROGRAM_FIRST_PART - 1], 0xFF);
        assert_eq!(*b.last().unwrap(), 1);
        assert!(!b.ends_with(&[0, 0]));
        assert_eq!(crc16(b"123456789"), 0x29B1);
        let raw = elcompiler_image();
        let (packed, used) = pack_some(&raw[0x2F00..0x3500], 100);
        assert!(packed.len() <= 100);
        assert_eq!(unpack_body(&packed), raw[0x2F00..0x2F00 + used]);
        let (packed, used) = pack_some(&raw[0x3000..0x3400], 100);
        assert_eq!((packed.len(), used), (10, 0x400)); // 255 + 255 + 255 + 255 + 4
                                                       // every area stays inside one 8 KB window of the receiver's
        for (a, b) in PIECE_AREAS {
            assert_eq!(a >> 13, (b - 1) >> 13);
        }
        assert_eq!(PIECE_AREAS.iter().map(|(a, b)| b - a).sum::<usize>(), 0x8000);
    }

    #[test]
    fn a_program_in_pieces_gets_past_a_bad_line_and_a_redial_carries_on() {
        let (p, blocks) = fake("100217");
        let f = elcompiler_program();
        let ops = [
            Op::Versions,
            Op::SendProgram {
                name: "DIAL1234".into(),
                bytes: f.clone(),
                phone_version: String::new(),
            },
        ];
        // a damaged packet and a lost one are sent again; the call goes on
        p.lock().unwrap().spoil_pieces = vec![(3, "damaged"), (12, "damaged"), (20, "lost")];
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &ops);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(rep.program_sent.as_deref(), Some("DIAL1234"));
        assert_eq!(p.lock().unwrap().memory, elcompiler_image());
        {
            let b = blocks.lock().unwrap();
            assert_eq!(b.len(), 2, "the header and the receiver's block");
            assert_eq!(b[1], receiver_block());
        }
        // the next call finds every area right and writes nothing
        let writes = p.lock().unwrap().writes;
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &ops);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(p.lock().unwrap().writes, writes);
        // a call cut short leaves the rest for the next one: only the areas still wrong go
        p.lock().unwrap().memory[0x6000..0x8000].fill(0xEE);
        let mut s = Session::new(Box::new(FakeWire(p.clone())), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &ops);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(p.lock().unwrap().memory, elcompiler_image());
        let more = p.lock().unwrap().writes - writes;
        assert!((16..80).contains(&more), "{more}");
    }

    #[test]
    fn a_line_too_bad_for_pieces_is_worth_a_redial_after_the_phone_hangs_up() {
        let (p, _) = fake("100217");
        // every packet from the 5th on is lost
        p.lock().unwrap().spoil_pieces = (4..60).map(|n| (n, "lost")).collect();
        let ops = [Op::SendProgram {
            name: "DIAL1234".into(),
            bytes: elcompiler_program(),
            phone_version: "05.04.04".into(),
        }];
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let rep = s.call(&setup(), &ops);
        assert!(rep.worth_redialing && !rep.busy, "{}", rep.result);
        assert!(rep.redial_after >= 30);
        assert!(Fail::NoConnect("BUSY".into(), true).busy());
        assert!(Fail::NoConnect("NO CARRIER: the line is busy (486 Busy Here)".into(), true).busy());
        assert!(!Fail::NoConnect("NO ANSWER".into(), true).busy());
    }
    #[test]
    fn program_download_sends_header_and_blocks_then_ends_the_call() {
        let (p, blocks) = fake("100217");
        let f = sample_program(b"050404");
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let ops = [
            Op::Versions,
            Op::SendProgram {
                name: "PCM0504".into(),
                bytes: f.clone(),
                phone_version: String::new(),
            },
            Op::Status,
        ];
        let rep = s.call(&setup(), &ops);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(rep.program_sent.as_deref(), Some("PCM0504"));
        assert!(rep.status.is_none(), "nothing more is asked after a program");
        let b = blocks.lock().unwrap();
        assert_eq!(b[0].len(), SPEED_HEADER_LEN);
        assert_eq!(b[0][16], 0x55, "a program header keeps byte 16");
        let sent: Vec<u8> = b[1..].concat();
        assert_eq!(&sent[..sent.len() - 2], &f[SPEED_BODY_START..]);
        assert!(b[1..].iter().all(|x| x.len() <= 1026));
    }

    #[test]
    fn speed_dial_download_sends_a_109_byte_header() {
        let (p, blocks) = fake("100217");
        let mut file = speed_dial_file(&[(20, speed_digits("18005550100").unwrap())]);
        file[16] = 0x77; // PNM zeroes this header byte before sending
        let mut s = Session::new(Box::new(FakeWire(p)), None, Arc::new(AtomicBool::new(false)));
        let ops = [
            Op::SendSpeedDial {
                name: "STANDARD".into(),
                bytes: file.clone(),
            },
            Op::Store,
        ];
        let rep = s.call(&setup(), &ops);
        assert_eq!(rep.result, "Completed", "{}", s.log.join("\n"));
        assert_eq!(rep.speed_dial_sent.as_deref(), Some("STANDARD"));
        assert_eq!(rep.stored, Some(true));
        let b = blocks.lock().unwrap();
        assert_eq!(b[0].len(), SPEED_HEADER_LEN);
        assert_eq!(&b[0][..6], &SPEED_DIAL_HEADER);
        assert_eq!(b[0][16], 0);
        let sent: Vec<u8> = b[1..].concat();
        assert!(sent.ends_with(&[0, 0]));
        assert_eq!(&sent[..sent.len() - 2], &file[SPEED_BODY_START..]);
    }
}
