//! A built-in modem that places its calls over SIP instead of a phone line.
//!
//! It behaves like the Hayes modem on a COM port as far as the rest of the program can tell:
//! it takes AT commands (`ATZ`, `ATS37=5`, `ATDT<number>`, `ATH0`...), answers `OK`, and on
//! `ATD` makes a SIP call (G.711 u-law audio), carries real modem tones over it with the
//! software modem in `softmodem` (Bell 212A at 1200 bit/s or Bell 103 at 300, characters 7E1)
//! and reports `CONNECT 1200`, `BUSY` or `NO CARRIER`. In a call, bytes pass straight through
//! until `+++` brings it back to commands.
//!
//! Outgoing calls need no registration (most providers challenge each INVITE with a digest
//! instead). To take calls (a payphone calling home), start it with `SipModem::listen`: it then
//! registers with the server and keeps the registration fresh, says `RING` while a call rings,
//! and `ATA` answers it (see `inbound`).
//!
//! Taken from the Telelink Rewritten project (src/sip). Changes for the payphone manager:
//! characters are 8N1 by default (the Elcotel phone ignores a 7E1 logon), the account is the
//! one typed into this program's Modem Settings, and call progress is reported as "SIP: ..."
//! lines. Nothing is read from other programs.

mod inbound;
pub mod msg;
pub mod softmodem;

use inbound::{Answered, Line, Ringing, RING_EVERY};

use msg::{
    build_response, build_sdp, new_branch, param, parse_sdp, random_hex, tag_of, uri_of, Challenge, RequestSpec, SipMsg,
};
pub use softmodem::CharFormat;
use softmodem::{linear_to_ulaw, Event, SoftModem, Speed};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The SIP account to call from.
#[derive(Clone, Debug, PartialEq)]
pub struct SipConfig {
    pub server: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub chars: CharFormat,
}

impl Default for SipConfig {
    fn default() -> Self {
        SipConfig {
            server: String::new(),
            port: 5060,
            user: String::new(),
            password: String::new(),
            chars: CharFormat::N8,
        }
    }
}

#[derive(Default)]
struct Shared {
    /// Bytes from the program, not yet handled.
    input: Vec<u8>,
    /// Bytes for the program (command results, or data from the far end).
    output: Vec<u8>,
    stop: bool,
}

/// The modem as the rest of the program sees it: write bytes, read bytes (carrier loss arrives as "NO CARRIER").
pub struct SipModem {
    sh: Arc<Mutex<Shared>>,
    /// The modem's thread, waited for when it closes so a call is hung up and the
    /// registration taken back before the program moves on (or quits).
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SipModem {
    /// A modem for placing calls.
    pub fn start(cfg: SipConfig) -> SipModem {
        Self::begin(cfg, false)
    }
    /// A modem that also takes calls: it registers with the SIP server until it's dropped.
    pub fn listen(cfg: SipConfig) -> SipModem {
        Self::begin(cfg, true)
    }
    fn begin(cfg: SipConfig, listen: bool) -> SipModem {
        let sh = Arc::new(Mutex::new(Shared::default()));
        let s2 = sh.clone();
        let thread = std::thread::spawn(move || {
            let mut h = Hayes::new(cfg, s2);
            if listen {
                match Line::open(&h.cfg) {
                    Ok(l) => h.line = Some(l),
                    Err(e) => h.say(&format!("SIP: can't take calls: {e}")),
                }
            }
            h.run()
        });
        SipModem {
            sh,
            thread: Some(thread),
        }
    }
    pub fn write(&self, b: &[u8]) {
        self.sh.lock().unwrap().input.extend_from_slice(b);
    }
    pub fn read(&self) -> Vec<u8> {
        std::mem::take(&mut self.sh.lock().unwrap().output)
    }
}

impl Drop for SipModem {
    fn drop(&mut self) {
        self.sh.lock().unwrap().stop = true;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ------------------------------------------------------------------------- AT commands

struct Hayes {
    cfg: SipConfig,
    sh: Arc<Mutex<Shared>>,
    input_line: Vec<u8>,
    /// S7: seconds to wait for the call to connect.
    s7: u64,
    /// S37: 5 = 1200 bit/s, 3 = 300 bit/s (as ATS37=5 / ATS37=3 pick).
    speed: Speed,
    data_mode: bool,
    call: Option<Call>,
    /// The registration, when taking calls.
    line: Option<Line>,
    /// A call ringing here, not answered yet.
    ringing: Option<Ringing>,
    /// S0: answer by itself after this many rings (0 = only on ATA).
    s0: u32,
    /// Notes that came during a call, said when the program talks to the modem again.
    held: Vec<String>,
}

impl Hayes {
    fn new(cfg: SipConfig, sh: Arc<Mutex<Shared>>) -> Hayes {
        Hayes {
            cfg,
            sh,
            input_line: Vec::new(),
            s7: 60,
            speed: Speed::Auto,
            data_mode: false,
            call: None,
            line: None,
            ringing: None,
            s0: 0,
            held: Vec::new(),
        }
    }

    /// A "SIP: ..." note now, or after the call if the program is talking to the phone.
    fn note(&mut self, text: String) {
        if self.data_mode {
            self.held.push(text);
        } else {
            for h in std::mem::take(&mut self.held) {
                self.say(&format!("SIP: {h}"));
            }
            self.say(&format!("SIP: {text}"));
        }
    }

    /// The registration and calls coming in.
    fn poll_line(&mut self) {
        let Some(line) = self.line.as_mut() else { return };
        let msgs = line.poll();
        let notes = std::mem::take(&mut line.notes);
        for n in notes {
            self.note(n);
        }
        for m in msgs {
            self.on_line_msg(m);
        }
        if let (Some(r), Some(_)) = (self.ringing.as_mut(), self.line.as_ref()) {
            if Instant::now() >= r.next_ring {
                r.next_ring += RING_EVERY;
                r.rings += 1;
                let answer_now = self.s0 > 0 && r.rings > self.s0;
                if answer_now {
                    self.answer();
                } else {
                    self.say("RING");
                }
            }
        }
    }

    fn on_line_msg(&mut self, m: SipMsg) {
        let Some(line) = self.line.as_ref() else { return };
        if let Some(call) = self.call.as_mut() {
            if m.call_id() == call.invite.call_id {
                if let Err(result) = call.on_sip(&m) {
                    self.call_over(&result);
                }
                return;
            }
        }
        if !m.is_request() {
            return;
        }
        let method = m.method();
        let same_ringing = self.ringing.as_ref().is_some_and(|r| r.invite.call_id() == m.call_id());
        match method.as_str() {
            "INVITE" => {
                if same_ringing {
                    if let Some(r) = &self.ringing {
                        r.ring_again(line);
                    }
                } else if self.call.is_some() || self.ringing.is_some() {
                    let busy = build_response(&m, 486, "Busy Here", Some(&random_hex(10)), &[], None, &[]);
                    let _ = line.sock.send(&busy);
                    let who = inbound::caller_of(&m);
                    self.note(format!(
                        "a call from {who} came while the line was busy; turned it away"
                    ));
                } else {
                    let r = Ringing::start(line, m);
                    let who = r.caller.clone();
                    self.ringing = Some(r);
                    self.note(format!("incoming call from {who}"));
                }
            }
            "CANCEL" => {
                let ok = build_response(&m, 200, "OK", None, &[], None, &[]);
                let _ = line.sock.send(&ok);
                if same_ringing {
                    if let Some(r) = self.ringing.take() {
                        r.refuse(line, 487, "Request Terminated");
                        self.note(format!(
                            "the call from {} stopped ringing before it was answered",
                            r.caller
                        ));
                    }
                }
            }
            "ACK" => {}
            "BYE" => {
                let r = build_response(&m, 481, "Call/Transaction Does Not Exist", None, &[], None, &[]);
                let _ = line.sock.send(&r);
            }
            "OPTIONS" | "NOTIFY" => {
                let ok = build_response(&m, 200, "OK", None, &[("Allow", msg::ALLOW.to_string())], None, &[]);
                let _ = line.sock.send(&ok);
            }
            _ => {
                let r = build_response(&m, 501, "Not Implemented", None, &[], None, &[]);
                let _ = line.sock.send(&r);
            }
        }
    }

    /// ATA: pick up the ringing call.
    fn answer(&mut self) {
        let (Some(r), Some(line)) = (self.ringing.take(), self.line.as_ref()) else {
            return self.say("NO CARRIER");
        };
        match Call::answer(&self.cfg, line, &r, self.speed) {
            Ok(c) => self.call = Some(c),
            Err((code, why)) => {
                r.refuse(
                    line,
                    code,
                    if code == 488 {
                        "Not Acceptable Here"
                    } else {
                        "Server Internal Error"
                    },
                );
                self.note(format!("couldn't answer: {why}"));
                self.say("NO CARRIER");
            }
        }
    }

    /// The call ended (`result` is NO CARRIER or the like).
    fn call_over(&mut self, result: &str) {
        let notes = self.call.take().map(|c| c.notes).unwrap_or_default();
        self.data_mode = false;
        for n in notes {
            self.note(n);
        }
        self.say(result);
    }

    fn say(&self, text: &str) {
        self.sh
            .lock()
            .unwrap()
            .output
            .extend_from_slice(format!("\r\n{text}\r\n").as_bytes());
    }

    fn run(mut self) {
        loop {
            let (input, stop) = {
                let mut s = self.sh.lock().unwrap();
                (std::mem::take(&mut s.input), s.stop)
            };
            if stop {
                self.hang_up();
                if let Some(l) = self.line.as_mut() {
                    l.close();
                }
                return;
            }
            if !input.is_empty() {
                self.take_input(&input);
            }
            self.poll_line();
            if let Some(call) = self.call.as_mut() {
                match call.poll() {
                    Ok(Some(Event::Connected(speed))) => {
                        self.data_mode = true;
                        self.say(&format!("CONNECT {speed}"));
                    }
                    Ok(Some(_)) | Ok(None) => {}
                    Err(result) => self.call_over(&result),
                }
                if !self.data_mode {
                    let notes = self
                        .call
                        .as_mut()
                        .map(|c| std::mem::take(&mut c.notes))
                        .unwrap_or_default();
                    for n in notes {
                        self.say(&format!("SIP: {n}"));
                    }
                }
                if let Some(call) = self.call.as_mut() {
                    let got = std::mem::take(&mut call.received);
                    // after +++ the program is talking to the modem, not the phone
                    if !got.is_empty() && self.data_mode {
                        self.sh.lock().unwrap().output.extend(got);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn take_input(&mut self, input: &[u8]) {
        if self.data_mode {
            // The escape: "+++" on its own (the program sends it after a pause).
            if input == b"+++" {
                self.data_mode = false;
                self.say("OK");
            } else if let Some(c) = self.call.as_mut() {
                c.modem.send(input);
            }
            return;
        }
        for &b in input {
            match b {
                b'\r' | b'\n' => {
                    // (a "+++" sent just as the call ended comes before the next command)
                    let raw = String::from_utf8_lossy(&std::mem::take(&mut self.input_line))
                        .trim()
                        .trim_start_matches('+')
                        .to_string();
                    let line = raw.to_ascii_uppercase();
                    if line.starts_with("ATD") {
                        // keep the dial target's case (sip: addresses)
                        let t = raw[3..].trim_start();
                        let t = if t.len() > 1
                            && matches!(t.as_bytes()[0], b'T' | b't' | b'P' | b'p')
                            && !t[..4.min(t.len())].eq_ignore_ascii_case("sip:")
                        {
                            &t[1..]
                        } else {
                            t
                        };
                        self.dial(t.trim());
                    } else if !line.is_empty() {
                        self.command(&line);
                    }
                }
                8 => {
                    self.input_line.pop();
                }
                _ => self.input_line.push(b),
            }
        }
    }

    /// One command line (`AT...`).
    fn command(&mut self, line: &str) {
        let Some(rest) = line.strip_prefix("AT") else {
            return self.say("ERROR");
        };
        let c: Vec<char> = rest.chars().collect();
        let mut i = 0;
        let number = |from: usize| -> (u32, usize) {
            let mut j = from;
            while j < c.len() && c[j].is_ascii_digit() {
                j += 1;
            }
            (c[from..j].iter().collect::<String>().parse().unwrap_or(0), j)
        };
        while i < c.len() {
            let ch = c[i];
            i += 1;
            match ch {
                'D' => {
                    let target: String = c[i..]
                        .iter()
                        .collect::<String>()
                        .trim_start_matches(['T', 'P'])
                        .to_string();
                    return self.dial(target.trim());
                }
                'A' => return self.answer(),
                'H' => {
                    self.hang_up();
                    i = number(i).1;
                }
                'Z' => {
                    self.hang_up();
                    self.s7 = 60;
                    self.speed = Speed::Auto;
                    i = number(i).1;
                }
                'O' => {
                    return if self.call.as_ref().is_some_and(|c| c.modem.connected().is_some()) {
                        self.data_mode = true;
                        self.say("CONNECT")
                    } else {
                        self.say("NO CARRIER")
                    };
                }
                'S' => {
                    let (reg, j) = number(i);
                    i = j;
                    if c.get(i) == Some(&'=') {
                        let (v, j) = number(i + 1);
                        i = j;
                        match reg {
                            0 => self.s0 = v,
                            7 => self.s7 = v.clamp(5, 255) as u64,
                            37 => self.speed = if v <= 3 { Speed::B300 } else { Speed::B1200 },
                            _ => {}
                        }
                    }
                }
                '&' => i = number(i + 1).1,
                c if c.is_ascii_alphabetic() => i = number(i).1,
                _ => {}
            }
        }
        self.say("OK");
    }

    fn dial(&mut self, target: &str) {
        self.hang_up();
        let target: String = target
            .chars()
            .filter(|c| !matches!(c, ' ' | '-' | '(' | ')' | ',' | ';'))
            .collect();
        if target.is_empty() {
            return self.say("ERROR");
        }
        match Call::start(&self.cfg, &target, self.speed, Duration::from_secs(self.s7)) {
            Ok(c) => self.call = Some(c),
            Err(e) => {
                self.say(&format!("SIP: {e}"));
                self.say("NO CARRIER");
            }
        }
    }

    fn hang_up(&mut self) {
        if let (Some(r), Some(line)) = (self.ringing.take(), self.line.as_ref()) {
            // on hook while it rings: the caller hears busy
            r.refuse(line, 486, "Busy Here");
        }
        if let Some(mut c) = self.call.take() {
            c.end();
            for n in std::mem::take(&mut c.notes) {
                self.say(&format!("SIP: {n}"));
            }
        }
        self.data_mode = false;
    }
}

// ------------------------------------------------------------------------- the SIP call

#[derive(PartialEq)]
enum CallState {
    /// INVITE sent, waiting for the answer.
    Inviting,
    /// Answered; audio flowing.
    Up,
}

/// Puts the far end's audio packets back in order. A modem signal can't skip 20 ms: the bytes
/// in a lost packet are gone either way, but leaving the gap out would also shift everything
/// after it, so a packet that never comes is replaced by a repeat of the one before it.
#[derive(Default)]
struct AudioIn {
    ssrc: u32,
    next: Option<u16>,
    /// Packets that came early, waiting for the one before them.
    held: Vec<(u16, Vec<i16>)>,
    last: Vec<i16>,
    got: u32,
    lost: u32,
    late: u32,
}

/// Packets to hold back (20 ms each) before giving up on a missing one.
const REORDER_DEPTH: usize = 3;

impl AudioIn {
    /// Take one packet; returns the audio that is now ready, in order.
    fn take(&mut self, ssrc: u32, seq: u16, samples: Vec<i16>) -> Vec<i16> {
        self.got += 1;
        let ahead = self.next.map(|n| seq.wrapping_sub(n) as i16).unwrap_or(0);
        if self.next.is_none() || ssrc != self.ssrc || !(-50..=50).contains(&ahead) {
            // the first packet, or the far end started a new stream
            self.ssrc = ssrc;
            self.next = Some(seq);
            self.held.clear();
        } else if ahead < 0 || self.held.iter().any(|h| h.0 == seq) {
            self.late += 1;
            return Vec::new();
        }
        self.held.push((seq, samples));
        let mut out = Vec::new();
        while let Some(want) = self.next {
            if let Some(p) = self.held.iter().position(|h| h.0 == want) {
                let (_, s) = self.held.swap_remove(p);
                out.extend_from_slice(&s);
                self.last = s;
            } else if self.held.len() > REORDER_DEPTH {
                self.lost += 1;
                out.extend_from_slice(&self.last);
            } else {
                break;
            }
            self.next = Some(want.wrapping_add(1));
        }
        out
    }
}

/// What a receiver says about our audio (RTCP reception report).
struct Reception {
    lost: i32,
    /// In samples (8 per ms).
    jitter: u32,
}

fn reception_reports(mut p: &[u8], ssrc: u32) -> Vec<Reception> {
    let word = |b: &[u8], i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut out = Vec::new();
    while p.len() >= 8 && p[0] >> 6 == 2 {
        let len = ((p[2] as usize) << 8 | p[3] as usize) * 4 + 4;
        if len > p.len() {
            break;
        }
        let blocks = match p[1] {
            200 => 28,
            201 => 8,
            _ => len,
        };
        for b in p[blocks.min(len)..len]
            .chunks(24)
            .filter(|b| b.len() == 24)
            .take((p[0] & 31) as usize)
        {
            if word(b, 0) == ssrc {
                out.push(Reception {
                    lost: (word(b, 4) << 8) as i32 >> 8,
                    jitter: word(b, 12),
                });
            }
        }
        p = &p[len..];
    }
    out
}

/// A socket for the audio on an even port and, if it's free, one on the port after it for the
/// reports about it.
fn audio_sockets() -> std::io::Result<(UdpSocket, Option<UdpSocket>)> {
    for _ in 0..20 {
        let rtp = UdpSocket::bind("0.0.0.0:0")?;
        let port = rtp.local_addr()?.port();
        if port % 2 == 0 {
            if let Ok(c) = UdpSocket::bind(("0.0.0.0", port + 1)) {
                c.set_nonblocking(true)?;
                return Ok((rtp, Some(c)));
            }
        }
    }
    Ok((UdpSocket::bind("0.0.0.0:0")?, None))
}

struct Call {
    cfg: SipConfig,
    sip: UdpSocket,
    rtp: UdpSocket,
    /// The port after `rtp`'s, for the far end's reports on our audio.
    rtcp: Option<UdpSocket>,
    next_report: Instant,
    heard: Option<Reception>,
    host: String,
    /// The address others see us at (learned from the server's `received`/`rport`).
    public: (String, u16),
    invite: RequestSpec,
    branch: String,
    to_tag: Option<String>,
    remote_target: String,
    routes: Vec<String>,
    remote_rtp: Option<SocketAddr>,
    state: CallState,
    authorized: bool,
    started: Instant,
    timeout: Duration,
    modem: SoftModem,
    next_frame: Instant,
    seq: u16,
    stamp: u32,
    ssrc: u32,
    received: Vec<u8>,
    /// Call progress for the log ("SIP: ...").
    notes: Vec<String>,
    audio: AudioIn,
    /// The server's password challenge, kept to sign the hang-up too.
    challenge: Option<Challenge>,
    /// When to send the INVITE again if the server hasn't answered it (UDP can lose it).
    resend_at: Instant,
    resend_gap: Duration,
    server_replied: bool,
    said_ringing: bool,
    /// A call we answered shares the registration's socket: the modem reads it and hands
    /// the call's messages over (`on_sip`), so the call doesn't read it itself.
    feed_only: bool,
    /// For a call we answered: our 200 OK, sent again until the server acknowledges it.
    answered: Option<Answered>,
    /// A voice call (`VoiceCall`): the audio is kept and keypad tones are sent instead of
    /// modem tones.
    voice: Option<VoiceAudio>,
}

/// The audio of a voice call.
#[derive(Default)]
struct VoiceAudio {
    /// What to send next (keypad tones in the audio); silence when empty.
    out: std::collections::VecDeque<i16>,
    /// Keypad tones as events, one per 20 ms frame (None: a frame of quiet between them).
    events: std::collections::VecDeque<Option<ToneEvent>>,
    /// The far end takes keypad tone events with this payload type (RFC 4733).
    event_pt: Option<u8>,
    /// The time stamp of the tone being sent.
    event_stamp: u32,
    /// What the far end said, not taken yet.
    heard: Vec<i16>,
}

/// One packet of a keypad tone event.
#[derive(Clone, Copy, Debug)]
struct ToneEvent {
    /// 0-9, 10 (*), 11 (#), 12-15 (A-D).
    code: u8,
    /// Which 20 ms frame of the tone (from 1); the duration so far is rame x 160.
    frame: u16,
    end: bool,
}

impl Call {
    fn start(cfg: &SipConfig, number: &str, speed: Speed, timeout: Duration) -> Result<Call, String> {
        Self::place(cfg, number, speed, timeout, false)
    }

    /// Place a call; oice makes it a voice call (VoiceCall), which also offers keypad tone
    /// events.
    fn place(cfg: &SipConfig, number: &str, speed: Speed, timeout: Duration, voice: bool) -> Result<Call, String> {
        if cfg.server.trim().is_empty() || cfg.user.trim().is_empty() {
            return Err("no SIP account set up (System Configuration)".into());
        }
        let host = cfg.server.trim().to_string();
        let server = (host.as_str(), cfg.port)
            .to_socket_addrs()
            .map_err(|e| format!("{host}: {e}"))?
            .find(|a| a.is_ipv4())
            .ok_or(format!("{host}: no address"))?;
        let sip = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
        sip.connect(server).map_err(|e| e.to_string())?;
        let (rtp, rtcp) = audio_sockets().map_err(|e| e.to_string())?;
        sip.set_nonblocking(true).map_err(|e| e.to_string())?;
        rtp.set_nonblocking(true).map_err(|e| e.to_string())?;
        let local = sip.local_addr().map_err(|e| e.to_string())?;
        let ip = match local.ip() {
            IpAddr::V4(v) => v.to_string(),
            other => other.to_string(),
        };
        let uri = if number.starts_with("sip:") {
            number.to_string()
        } else {
            format!("sip:{number}@{host}")
        };
        let user = cfg.user.trim();
        let invite = RequestSpec {
            method: "INVITE".into(),
            uri: uri.clone(),
            from: format!("<sip:{user}@{host}>;tag={}", random_hex(10)),
            to: format!("<{uri}>"),
            call_id: format!("{}@{ip}", random_hex(16)),
            cseq: 1,
            contact: Some(format!("<sip:{user}@{ip}:{}>", local.port())),
            extra: Vec::new(),
            content_type: Some("application/sdp".into()),
            body: Vec::new(),
            auth: None,
        };
        rtp.local_addr().map_err(|e| e.to_string())?;
        let mut call = Call {
            cfg: cfg.clone(),
            sip,
            rtp,
            rtcp,
            next_report: Instant::now(),
            heard: None,
            host,
            public: (ip, local.port()),
            invite,
            branch: new_branch(),
            to_tag: None,
            remote_target: uri,
            routes: Vec::new(),
            remote_rtp: None,
            state: CallState::Inviting,
            authorized: false,
            started: Instant::now(),
            timeout,
            modem: SoftModem::new(true, speed, cfg.chars),
            next_frame: Instant::now(),
            seq: 0,
            stamp: 0,
            ssrc: u32::from_str_radix(&random_hex(8), 16).unwrap_or(1),
            received: Vec::new(),
            notes: Vec::new(),
            audio: AudioIn::default(),
            challenge: None,
            resend_at: Instant::now(),
            resend_gap: Duration::from_millis(500),
            server_replied: false,
            said_ringing: false,
            feed_only: false,
            answered: None,
            voice: voice.then(VoiceAudio::default),
        };
        call.invite.body = call.sdp(1);
        call.notes.push(format!(
            "calling {} through {}:{}",
            call.invite.uri, call.host, cfg.port
        ));
        call.send_invite();
        Ok(call)
    }

    fn send(&self, bytes: &[u8]) {
        let _ = self.sip.send(bytes);
    }

    /// Our audio offer (or answer): with keypad tone events on a voice call.
    fn sdp(&self, version: u32) -> Vec<u8> {
        let port = self.rtp.local_addr().map(|a| a.port()).unwrap_or(0);
        if self.voice.is_some() {
            msg::build_voice_sdp(&self.public.0, port, version)
        } else {
            build_sdp(&self.public.0, port, 0, false, version)
        }
    }

    fn send_invite(&mut self) {
        let b = self.invite.render(&self.public.0, self.public.1, &self.branch);
        self.send(&b);
        self.resend_gap = Duration::from_millis(500);
        self.resend_at = Instant::now() + self.resend_gap;
        self.server_replied = false;
    }

    /// What the line was like, for the log.
    fn note_audio(&mut self) {
        let a = std::mem::take(&mut self.audio);
        if a.got > 0 {
            self.notes.push(format!(
                "audio: {} packets received, {} lost, {} late",
                a.got, a.lost, a.late
            ));
            if let Some(r) = self.heard.take() {
                self.notes.push(format!(
                    "audio to the phone: {} packets sent, {} lost, jitter {:.0} ms (as far as the SIP server sees)",
                    self.stamp / 160,
                    r.lost,
                    r.jitter as f64 / 8.0
                ));
            }
        }
    }

    /// RTCP: send our sender report every 2 s and read what the far end says about the audio
    /// it gets from us.
    fn swap_reports(&mut self) {
        let Some(sock) = &self.rtcp else { return };
        let mut buf = [0u8; 2048];
        while let Ok((n, _)) = sock.recv_from(&mut buf) {
            if let Some(r) = reception_reports(&buf[..n], self.ssrc).pop() {
                self.heard = Some(r);
            }
        }
        let now = Instant::now();
        if now < self.next_report {
            return;
        }
        self.next_report = now + Duration::from_secs(2);
        if let Some(to) = self.remote_rtp {
            let to = SocketAddr::new(to.ip(), to.port().wrapping_add(1));
            let unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let sent = self.stamp / 160;
            let mut p = vec![0x80, 200, 0, 6];
            p.extend(self.ssrc.to_be_bytes());
            p.extend((unix.as_secs().wrapping_add(2_208_988_800) as u32).to_be_bytes());
            p.extend((((unix.subsec_nanos() as u64) << 32) / 1_000_000_000).to_be_bytes()[4..].iter());
            p.extend(self.stamp.to_be_bytes());
            p.extend(sent.to_be_bytes());
            p.extend((sent.wrapping_mul(160)).to_be_bytes());
            // a name for the stream (CNAME), as every report must carry
            p.extend([0x81, 202, 0, 3]);
            p.extend(self.ssrc.to_be_bytes());
            p.extend([1, 5]);
            p.extend(b"modem");
            p.push(0);
            let _ = sock.send_to(&p, to);
        }
    }

    /// ACK for a final answer to our INVITE (in the INVITE's transaction for failures).
    fn send_ack(&self, resp: &SipMsg, success: bool) {
        let mut ack = self.invite.clone();
        ack.method = "ACK".into();
        ack.to = resp.header("to").unwrap_or(&self.invite.to).to_string();
        ack.body.clear();
        ack.content_type = None;
        let branch = if success {
            ack.uri = self.remote_target.clone();
            ack.extra = self.routes.iter().map(|r| ("Route".to_string(), r.clone())).collect();
            new_branch()
        } else {
            self.branch.clone()
        };
        let b = ack.render(&self.public.0, self.public.1, &branch);
        self.send(&b);
    }

    /// Hang up: BYE when answered, CANCEL while ringing. Sent again until the server confirms
    /// it (for up to 1.5 s): a hang-up lost on the way would leave the line in use, and the next
    /// call would find it busy.
    fn end(&mut self) {
        self.note_audio();
        let mut req = self.invite.clone();
        req.body.clear();
        req.content_type = None;
        let up = self.state == CallState::Up;
        let mut branch = self.branch.clone();
        if up {
            req.method = "BYE".into();
            req.uri = self.remote_target.clone();
            req.cseq += 1;
            if let Some(t) = &self.to_tag {
                req.to = format!("{};tag={t}", self.invite.to);
            }
            req.extra = self.routes.iter().map(|r| ("Route".to_string(), r.clone())).collect();
            req.auth = self.sign("BYE", &req.uri);
            branch = new_branch();
        } else {
            req.method = "CANCEL".into();
        }
        let mut signed_again = false;
        let end = Instant::now() + Duration::from_millis(1500);
        let mut next = Instant::now();
        let mut buf = [0u8; 4096];
        while Instant::now() < end {
            if Instant::now() >= next {
                let b = req.render(&self.public.0, self.public.1, &branch);
                self.send(&b);
                next = Instant::now() + Duration::from_millis(500);
            }
            while let Ok(n) = self.sip.recv(&mut buf) {
                let Some(m) = SipMsg::parse(&buf[..n]) else { continue };
                if m.call_id() != self.invite.call_id {
                    continue;
                }
                if m.is_request() {
                    // both ends hung up at once
                    let ok = build_response(&m, 200, "OK", None, &[], None, &[]);
                    self.send(&ok);
                    if m.method() == "BYE" {
                        return;
                    }
                    continue;
                }
                let status = m.status();
                match m.method().as_str() {
                    "INVITE" if status >= 200 => {
                        self.send_ack(&m, status < 300);
                        if !up && status >= 300 {
                            return; // 487: the cancelled call is over
                        }
                    }
                    "BYE" if matches!(status, 401 | 407) && !signed_again => {
                        signed_again = true;
                        self.challenge = Challenge::from_response(&m);
                        req.auth = self.sign("BYE", &req.uri);
                        req.cseq += 1;
                        branch = new_branch();
                        next = Instant::now();
                    }
                    "BYE" if status >= 200 => return,
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if up {
            self.notes.push("the server didn't confirm the hang-up".into());
        }
    }

    /// The answer to the server's password challenge for a request, if it asked for one.
    fn sign(&mut self, method: &str, uri: &str) -> Option<(String, String)> {
        let user = self.cfg.user.trim().to_string();
        let password = self.cfg.password.clone();
        self.challenge.as_mut().map(|c| c.answer(&user, &password, method, uri))
    }

    /// Handle SIP and audio. `Err(result code)` ends the call.
    fn poll(&mut self) -> Result<Option<Event>, String> {
        let mut buf = [0u8; 4096];
        while !self.feed_only {
            let Ok(n) = self.sip.recv(&mut buf) else { break };
            if let Some(m) = SipMsg::parse(&buf[..n]) {
                self.on_sip(&m)?;
            }
        }
        if let Some(a) = self.answered.as_mut().filter(|a| !a.acked) {
            if Instant::now() >= a.resend_at {
                if a.since.elapsed() > Duration::from_secs(32) {
                    self.notes
                        .push("the SIP server never confirmed that we answered; hanging up".into());
                    self.end();
                    return Err("NO CARRIER".into());
                }
                a.gap = (a.gap * 2).min(Duration::from_secs(4));
                a.resend_at = Instant::now() + a.gap;
                let ok = a.ok.clone();
                self.send(&ok);
            }
        }
        if self.state == CallState::Inviting && !self.server_replied && Instant::now() >= self.resend_at {
            let b = self.invite.render(&self.public.0, self.public.1, &self.branch);
            self.send(&b);
            self.resend_gap = (self.resend_gap * 2).min(Duration::from_secs(4));
            self.resend_at = Instant::now() + self.resend_gap;
        }
        if self.state == CallState::Inviting && self.started.elapsed() > self.timeout {
            self.notes.push(if self.server_replied {
                format!("no answer within {} s", self.timeout.as_secs())
            } else {
                format!(
                    "no reply from the SIP server {}:{} (check its name and the firewall)",
                    self.host, self.cfg.port
                )
            });
            self.end();
            return Err("NO CARRIER".into());
        }
        if self.state != CallState::Up {
            return Ok(None);
        }
        // Audio in.
        while let Ok((n, from)) = self.rtp.recv_from(&mut buf) {
            if n <= 12 || buf[1] & 0x7F != 0 {
                continue;
            }
            // Symmetric RTP: answer where the audio comes from (helps behind NAT).
            self.remote_rtp = Some(from);
            let seq = u16::from_be_bytes([buf[2], buf[3]]);
            let ssrc = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
            let samples: Vec<i16> = buf[12..n].iter().map(|&u| ulaw_to_linear(u)).collect();
            let samples = self.audio.take(ssrc, seq, samples);
            if let Some(v) = self.voice.as_mut() {
                v.heard.extend_from_slice(&samples);
                continue;
            }
            let bytes = self.modem.receive(&samples);
            self.received.extend(bytes);
        }
        self.swap_reports();
        // Audio out: a 20 ms frame every 20 ms.
        let now = Instant::now();
        while now >= self.next_frame {
            if now - self.next_frame > Duration::from_millis(200) {
                self.next_frame = now;
            }
            self.next_frame += Duration::from_millis(20);
            let event = self
                .voice
                .as_mut()
                .and_then(|v| v.events.pop_front().map(|e| (e, v.event_pt)));
            if let Some((Some(e), Some(pt))) = event {
                // a keypad tone event (RFC 4733): the same time stamp for the whole tone
                let v = self.voice.as_mut().expect("voice call");
                if e.frame == 1 && !e.end {
                    v.event_stamp = self.stamp;
                }
                let mut pkt = Vec::with_capacity(16);
                pkt.push(0x80);
                pkt.push(if e.frame == 1 && !e.end { 0x80 | pt } else { pt });
                pkt.extend_from_slice(&self.seq.to_be_bytes());
                pkt.extend_from_slice(&v.event_stamp.to_be_bytes());
                pkt.extend_from_slice(&self.ssrc.to_be_bytes());
                pkt.push(e.code);
                pkt.push(if e.end { 0x80 | 10 } else { 10 });
                pkt.extend_from_slice(&(e.frame * 160).to_be_bytes());
                // (the end is sent three times: a lost one would leave the tone on)
                self.seq = self.seq.wrapping_add(1);
                self.stamp = self.stamp.wrapping_add(160);
                if let Some(to) = self.remote_rtp {
                    let _ = self.rtp.send_to(&pkt, to);
                }
                continue;
            }
            let samples = match self.voice.as_mut() {
                Some(v) => (0..160).map(|_| v.out.pop_front().unwrap_or(0)).collect(),
                None => self.modem.generate(160),
            };
            let mut pkt = Vec::with_capacity(172);
            pkt.extend_from_slice(&[0x80, 0]);
            pkt.extend_from_slice(&self.seq.to_be_bytes());
            pkt.extend_from_slice(&self.stamp.to_be_bytes());
            pkt.extend_from_slice(&self.ssrc.to_be_bytes());
            pkt.extend(samples.iter().map(|&s| linear_to_ulaw(s)));
            self.seq = self.seq.wrapping_add(1);
            self.stamp = self.stamp.wrapping_add(160);
            if let Some(to) = self.remote_rtp {
                let _ = self.rtp.send_to(&pkt, to);
            }
        }
        if self.voice.is_some() {
            return Ok(None);
        }
        for e in self.modem.take_events() {
            match e {
                Event::Connected(_) => return Ok(Some(e)),
                Event::Failed(why) => {
                    self.notes.push(format!("modem: {why}"));
                    self.end();
                    return Err("NO CARRIER".into());
                }
                Event::CarrierLost => {
                    self.notes.push("modem: the phone's carrier went away".into());
                    self.end();
                    return Err("NO CARRIER".into());
                }
                Event::Status(s) => self.notes.push(format!("modem: {s}")),
            }
        }
        Ok(None)
    }

    fn on_sip(&mut self, m: &SipMsg) -> Result<(), String> {
        if m.is_request() {
            // The far end hung up, or the server checks on us.
            let to_tag = self.invite.from.split("tag=").nth(1).map(|s| s.to_string());
            let method = m.method();
            if let Some(a) = self.answered.as_mut() {
                if method == "ACK" {
                    a.acked = true;
                } else if method == "INVITE" && m.cseq().0 == a.cseq {
                    // the server didn't get our 200 OK yet
                    let ok = a.ok.clone();
                    self.send(&ok);
                    return Ok(());
                }
            }
            if method == "ACK" {
                return Ok(());
            }
            if method == "INVITE" && m.call_id() == self.invite.call_id {
                // The server renews the call or moves its audio: answer with our audio address
                // again, or it would drop the call.
                if let Some(to) =
                    parse_sdp(&m.body).and_then(|s| format!("{}:{}", s.addr, s.port).parse::<SocketAddr>().ok())
                {
                    if to.port() != 0 && !to.ip().is_unspecified() {
                        self.remote_rtp = Some(to);
                    }
                }
                let port = self.rtp.local_addr().map(|a| a.port()).unwrap_or(0);
                let _ = port;
                let sdp = self.sdp(3);
                let contact = self.invite.contact.clone().unwrap_or_default();
                let ok = build_response(
                    m,
                    200,
                    "OK",
                    to_tag.as_deref(),
                    &[("Contact", contact)],
                    Some("application/sdp"),
                    &sdp,
                );
                self.send(&ok);
                return Ok(());
            }
            let ok = build_response(m, 200, "OK", to_tag.as_deref(), &[], None, &[]);
            self.send(&ok);
            return match method.as_str() {
                "BYE" | "CANCEL" => {
                    self.notes.push("the other end hung up".into());
                    self.note_audio();
                    Err("NO CARRIER".into())
                }
                _ => Ok(()),
            };
        }
        if m.method() != "INVITE" || m.call_id() != self.invite.call_id {
            return Ok(());
        }
        let status = m.status();
        self.server_replied = true;
        // Learn the address the server sees us at, for Contact and SDP.
        if let Some(via) = m.header("via") {
            if let (Some(ip), Some(port)) = (param(via, "received"), param(via, "rport").and_then(|p| p.parse().ok())) {
                self.public = (ip, port);
            }
        }
        match status {
            100..=199 => {
                if status >= 180 && !self.said_ringing {
                    self.said_ringing = true;
                    self.notes.push(format!("ringing ({status} {})", m.reason()));
                }
                Ok(())
            }
            200..=299 => {
                if self.state == CallState::Up {
                    self.send_ack(m, true); // a repeated 200 OK
                    return Ok(());
                }
                self.to_tag = m.header("to").and_then(tag_of);
                if let Some(c) = m.header("contact") {
                    self.remote_target = uri_of(c);
                }
                self.routes = m.header_all("record-route").into_iter().rev().collect();
                if let Some(sdp) = parse_sdp(&m.body) {
                    self.remote_rtp = format!("{}:{}", sdp.addr, sdp.port).parse().ok();
                    if let Some(v) = self.voice.as_mut() {
                        v.event_pt = sdp.event_pt.filter(|pt| sdp.payloads.contains(pt));
                        self.notes.push(match v.event_pt {
                            Some(pt) => format!("keypad tones go as events (RFC 4733, payload {pt})"),
                            None => "keypad tones go in the audio (the far end takes no tone events)".into(),
                        });
                    }
                }
                self.send_ack(m, true);
                self.state = CallState::Up;
                self.next_frame = Instant::now();
                self.notes.push(if self.voice.is_some() {
                    "answered".into()
                } else {
                    "answered; modems training".into()
                });
                Ok(())
            }
            401 | 407 if !self.authorized => {
                self.send_ack(m, false);
                self.challenge = Some(Challenge::from_response(m).ok_or("NO CARRIER")?);
                self.authorized = true;
                self.notes
                    .push(format!("server asked for the password ({status}); logging in"));
                let uri = self.invite.uri.clone();
                self.invite.auth = self.sign("INVITE", &uri);
                self.invite.cseq += 1;
                let user = self.cfg.user.trim().to_string();
                self.invite.contact = Some(format!("<sip:{user}@{}:{}>", self.public.0, self.public.1));
                let rtp_port = self.rtp.local_addr().map(|a| a.port()).unwrap_or(0);
                let _ = rtp_port;
                self.invite.body = self.sdp(2);
                self.branch = new_branch();
                self.send_invite();
                Ok(())
            }
            _ => {
                self.send_ack(m, false);
                self.notes.push(format!(
                    "call failed: {} {} after {} s ({} via {})",
                    status,
                    m.reason(),
                    self.started.elapsed().as_secs(),
                    self.invite.uri,
                    self.host
                ));
                Err(if matches!(status, 486 | 600) {
                    "BUSY".into()
                } else {
                    "NO CARRIER".into()
                })
            }
        }
    }
}

// ------------------------------------------------------------------------- voice calls

/// A plain voice call, for remote voice telemetry: no modem, the far end's audio is kept, and
/// keypad tones (DTMF, in the audio) can be sent. Drive it by calling `poll` every few ms.
pub struct VoiceCall {
    call: Call,
}

/// Where a voice call is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VoiceState {
    Calling,
    Answered,
}

impl VoiceCall {
    /// Place the call; it rings until answered, refused or `timeout`.
    pub fn dial(cfg: &SipConfig, number: &str, timeout: Duration) -> Result<VoiceCall, String> {
        let call = Call::place(cfg, number, Speed::Auto, timeout, true)?;
        Ok(VoiceCall { call })
    }
    /// Handle SIP and audio. `Err` (NO CARRIER, BUSY) means the call is over.
    pub fn poll(&mut self) -> Result<VoiceState, String> {
        self.call.poll()?;
        Ok(if self.call.state == CallState::Up {
            VoiceState::Answered
        } else {
            VoiceState::Calling
        })
    }
    /// Send keypad tones (0-9, *, #, A-D), each 120 ms with 120 ms of quiet after it: as
    /// events (RFC 4733) when the far end took them, else in the audio.
    pub fn key(&mut self, keys: &str) {
        if let Some(v) = self.call.voice.as_mut() {
            for k in keys.chars() {
                match (v.event_pt, event_code(k)) {
                    (Some(_), Some(code)) => {
                        for frame in 1..=6 {
                            v.events.push_back(Some(ToneEvent {
                                code,
                                frame,
                                end: false,
                            }));
                        }
                        for _ in 0..3 {
                            v.events.push_back(Some(ToneEvent {
                                code,
                                frame: 6,
                                end: true,
                            }));
                        }
                        // 120 ms of quiet after it, less the three end packets' 60 ms
                        for _ in 0..3 {
                            v.events.push_back(None);
                        }
                    }
                    _ => {
                        v.out.extend(dtmf(k, 120));
                        v.out.extend(std::iter::repeat_n(0i16, 8 * 120));
                    }
                }
            }
        }
    }
    /// True while keypad tones are still going out.
    pub fn keying(&self) -> bool {
        self.call
            .voice
            .as_ref()
            .is_some_and(|v| !v.out.is_empty() || !v.events.is_empty())
    }
    /// How keypad tones are sent: true for events (RFC 4733), false in the audio.
    pub fn tones_as_events(&self) -> bool {
        self.call.voice.as_ref().is_some_and(|v| v.event_pt.is_some())
    }
    /// What the far end said since the last call (8000 samples a second).
    pub fn take_heard(&mut self) -> Vec<i16> {
        self.call
            .voice
            .as_mut()
            .map(|v| std::mem::take(&mut v.heard))
            .unwrap_or_default()
    }
    /// Call progress for the log.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.call.notes)
    }
    /// Hang up; returns the last notes.
    pub fn hang_up(mut self) -> Vec<String> {
        self.call.end();
        std::mem::take(&mut self.call.notes)
    }
}

/// A key's event code (RFC 4733): 0-9, * 10, # 11, A-D 12-15.
fn event_code(key: char) -> Option<u8> {
    match key.to_ascii_uppercase() {
        d @ '0'..='9' => Some(d as u8 - b'0'),
        '*' => Some(10),
        '#' => Some(11),
        l @ 'A'..='D' => Some(l as u8 - b'A' + 12),
        _ => None,
    }
}

/// One keypad tone: the key's two frequencies for `ms` milliseconds, 8000 samples a second.
/// Unknown keys give silence.
pub fn dtmf(key: char, ms: usize) -> Vec<i16> {
    let (row, col) = match key.to_ascii_uppercase() {
        '1' => (697.0, 1209.0),
        '2' => (697.0, 1336.0),
        '3' => (697.0, 1477.0),
        'A' => (697.0, 1633.0),
        '4' => (770.0, 1209.0),
        '5' => (770.0, 1336.0),
        '6' => (770.0, 1477.0),
        'B' => (770.0, 1633.0),
        '7' => (852.0, 1209.0),
        '8' => (852.0, 1336.0),
        '9' => (852.0, 1477.0),
        'C' => (852.0, 1633.0),
        '*' => (941.0, 1209.0),
        '0' => (941.0, 1336.0),
        '#' => (941.0, 1477.0),
        'D' => (941.0, 1633.0),
        _ => return vec![0; 8 * ms],
    };
    let tau = std::f64::consts::TAU;
    (0..8 * ms)
        .map(|i| {
            let t = i as f64 / softmodem::RATE;
            // about -9 dBm0 for each tone; the high tone a little louder ("twist"), as phones send
            (6500.0 * (tau * row * t).sin() + 8000.0 * (tau * col * t).sin()) as i16
        })
        .collect()
}

/// Ask the server whether it knows the account, without placing a call: a REGISTER that names
/// no contact only asks (RFC 3261, 10.2.3), so nothing changes on the server.
pub fn check_account(cfg: &SipConfig) -> Result<String, String> {
    let host = cfg.server.trim().to_string();
    let user = cfg.user.trim().to_string();
    let server = (host.as_str(), cfg.port)
        .to_socket_addrs()
        .map_err(|e| format!("can't find the SIP server {host}: {e}"))?
        .find(|a| a.is_ipv4())
        .ok_or(format!("can't find the SIP server {host}"))?;
    let sip = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
    sip.connect(server).map_err(|e| e.to_string())?;
    sip.set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(|e| e.to_string())?;
    let local = sip.local_addr().map_err(|e| e.to_string())?;
    let ip = local.ip().to_string();
    let uri = format!("sip:{host}");
    let mut req = RequestSpec {
        method: "REGISTER".into(),
        uri: uri.clone(),
        from: format!("<sip:{user}@{host}>;tag={}", random_hex(10)),
        to: format!("<sip:{user}@{host}>"),
        call_id: format!("{}@{ip}", random_hex(16)),
        cseq: 1,
        contact: None,
        extra: Vec::new(),
        content_type: None,
        body: Vec::new(),
        auth: None,
    };
    let mut branch = new_branch();
    let end = Instant::now() + Duration::from_secs(8);
    let mut next = Instant::now();
    let mut gap = Duration::from_millis(500);
    let mut signed = false;
    let mut buf = [0u8; 4096];
    while Instant::now() < end {
        if Instant::now() >= next {
            let _ = sip.send(&req.render(&ip, local.port(), &branch));
            next = Instant::now() + gap;
            gap *= 2;
        }
        let Ok(n) = sip.recv(&mut buf) else { continue };
        let Some(m) = SipMsg::parse(&buf[..n]) else { continue };
        // an answer to the request before this one can still come in
        if m.is_request() || m.call_id() != req.call_id || m.cseq().0 != req.cseq {
            continue;
        }
        match m.status() {
            100..=199 => {}
            200..=299 => return Ok("the SIP server accepted the user name and password".into()),
            401 | 407 if !signed => {
                signed = true;
                let mut c =
                    Challenge::from_response(&m).ok_or("the SIP server asked for a login this program can't do")?;
                req.auth = Some(c.answer(&user, &cfg.password, "REGISTER", &uri));
                req.cseq += 1;
                branch = new_branch();
                next = Instant::now();
                gap = Duration::from_millis(500);
            }
            s @ (401 | 403 | 404 | 407) => {
                return Err(format!(
                    "the SIP server refused the account ({s} {}): check the user name and password",
                    m.reason()
                ))
            }
            s => return Err(format!("the SIP server answered {s} {}", m.reason())),
        }
    }
    Err(format!(
        "no reply from the SIP server {host}:{} (check its name, the port and the firewall)",
        cfg.port
    ))
}

fn ulaw_to_linear(u: u8) -> i16 {
    let u = !u;
    let sign = u & 0x80;
    let exp = (u >> 4) & 0x07;
    let mant = (u & 0x0F) as i32;
    let mag = (((mant << 3) + 0x84) << exp) - 0x84;
    (if sign != 0 { -mag } else { mag }) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ulaw_round_trip() {
        for s in [-30000i16, -1000, -8, 0, 8, 1000, 30000] {
            let back = ulaw_to_linear(linear_to_ulaw(s));
            assert!(
                (back as i32 - s as i32).abs() <= (s as i32).abs() / 16 + 8,
                "{s} -> {back}"
            );
        }
    }

    #[test]
    fn audio_packets_are_put_in_order_and_gaps_filled() {
        let mut a = AudioIn::default();
        let pkt = |v: i16| vec![v; 4];
        assert_eq!(a.take(1, 65534, pkt(1)), pkt(1));
        assert!(a.take(1, 0, pkt(3)).is_empty(), "65535 is still missing");
        assert_eq!(a.take(1, 65535, pkt(2)), [pkt(2), pkt(3)].concat());
        assert!(a.take(1, 65535, pkt(2)).is_empty(), "a repeat is dropped");
        // packet 1 never comes: after three more it is filled with a repeat of packet 0
        for s in 2..=4 {
            assert!(a.take(1, s, pkt(10 + s as i16)).is_empty());
        }
        assert_eq!(
            a.take(1, 5, pkt(15)),
            [pkt(3), pkt(12), pkt(13), pkt(14), pkt(15)].concat()
        );
        assert_eq!((a.lost, a.late), (1, 1));
        // a new stream starts afresh
        assert_eq!(a.take(2, 900, pkt(7)), pkt(7));
        assert_eq!(a.lost, 1);
    }

    #[test]
    fn answers_at_commands_without_a_call() {
        let m = SipModem::start(SipConfig::default());
        m.write(b"ATZ\rATE1Q0V1S37=5L3\r");
        std::thread::sleep(Duration::from_millis(100));
        let t = String::from_utf8(m.read()).unwrap();
        assert_eq!(t.matches("OK").count(), 2);
        m.write(b"ATDT5550101234\r");
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            String::from_utf8(m.read()).unwrap().contains("NO CARRIER"),
            "no account set up"
        );
    }

    /// Taking a call through a stand-in SIP server on this computer: the modem registers
    /// (signing in when asked), rings on the server's INVITE, answers it on ATA with its audio
    /// address, and reports NO CARRIER when the caller hangs up; it ends by unregistering.
    #[test]
    fn takes_a_call_when_listening() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let m = SipModem::listen(SipConfig {
            server: "127.0.0.1".into(),
            port: server.local_addr().unwrap().port(),
            user: "home".into(),
            password: "pw".into(),
            ..Default::default()
        });
        let mut buf = [0u8; 8192];
        let get = |want: &str| -> (SipMsg, SocketAddr) {
            let mut b = [0u8; 8192];
            loop {
                let (n, from) = server.recv_from(&mut b).expect(want);
                if let Some(msg) = SipMsg::parse(&b[..n]) {
                    if msg.method() == want {
                        return (msg, from);
                    }
                }
            }
        };
        // the registration: asked for a password, then accepted
        let (reg, pc) = get("REGISTER");
        assert!(reg.header("contact").is_some());
        assert_eq!(reg.header("expires"), Some("300"));
        let challenge = build_response(
            &reg,
            401,
            "Unauthorized",
            None,
            &[("WWW-Authenticate", "Digest realm=\"t\", nonce=\"n1\"".to_string())],
            None,
            &[],
        );
        server.send_to(&challenge, pc).unwrap();
        let (reg, _) = get("REGISTER");
        assert!(reg
            .header("authorization")
            .is_some_and(|a| a.contains("username=\"home\"")));
        let contact = reg.header("contact").unwrap().to_string();
        let ok = build_response(
            &reg,
            200,
            "OK",
            Some("s1"),
            &[("Contact", format!("{contact};expires=60"))],
            None,
            &[],
        );
        server.send_to(&ok, pc).unwrap();
        // a call comes in
        let caller_rtp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rtp_port = caller_rtp.local_addr().unwrap().port();
        let invite = RequestSpec {
            method: "INVITE".into(),
            uri: uri_of(&contact),
            from: "<sip:5550004321@127.0.0.1>;tag=c1".into(),
            to: "<sip:5550001234@127.0.0.1>".into(),
            call_id: "call-1".into(),
            cseq: 7,
            contact: Some("<sip:5550004321@127.0.0.1:5999>".into()),
            extra: Vec::new(),
            content_type: Some("application/sdp".into()),
            body: build_sdp("127.0.0.1", rtp_port, 0, false, 1),
            auth: None,
        };
        server
            .send_to(&invite.render("127.0.0.1", 5999, &new_branch()), pc)
            .unwrap();
        let mut said = String::new();
        let end = Instant::now() + Duration::from_secs(5);
        while !said.contains("RING") && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
            said.push_str(&String::from_utf8_lossy(&m.read()));
        }
        assert!(said.contains("incoming call from 5550004321"), "{said}");
        assert!(said.contains("RING"), "{said}");
        m.write(b"ATA\r");
        let ok = loop {
            let (n, _) = server.recv_from(&mut buf).expect("200 OK");
            let r = SipMsg::parse(&buf[..n]).unwrap();
            if r.status() == 200 && r.method() == "INVITE" {
                break r;
            }
        };
        let to = ok.header("to").unwrap().to_string();
        assert!(tag_of(&to).is_some());
        assert!(parse_sdp(&ok.body).is_some_and(|s| s.port != 0 && s.payloads.contains(&0)));
        // the modem's answer tone comes to the caller's audio address
        caller_rtp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        assert!(caller_rtp.recv_from(&mut buf).is_ok(), "no audio from the modem");
        let mut ack = invite.clone();
        ack.method = "ACK".into();
        ack.to = to.clone();
        ack.body.clear();
        server
            .send_to(&ack.render("127.0.0.1", 5999, &new_branch()), pc)
            .unwrap();
        // the caller hangs up
        let mut bye = ack.clone();
        bye.method = "BYE".into();
        bye.cseq = 8;
        server
            .send_to(&bye.render("127.0.0.1", 5999, &new_branch()), pc)
            .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let mut said = String::new();
        while !said.contains("NO CARRIER") && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
            said.push_str(&String::from_utf8_lossy(&m.read()));
        }
        assert!(said.contains("NO CARRIER"), "{said}");
        // closing the modem takes the registration back
        drop(m);
        let (reg, _) = get("REGISTER");
        assert_eq!(reg.header("expires"), Some("0"));
    }

    #[test]
    fn keypad_event_codes() {
        let codes: Vec<_> = "059*#Ad".chars().map(event_code).collect();
        assert_eq!(codes, [0, 5, 9, 10, 11, 12, 15].map(Some).to_vec());
        assert_eq!(event_code('x'), None);
        let sdp = String::from_utf8(msg::build_voice_sdp("10.0.0.1", 4000, 1)).unwrap();
        assert!(sdp.contains("RTP/AVP 0 101"));
        assert!(sdp.contains("telephone-event/8000"));
    }

    #[test]
    fn payphone_calls_use_8n1() {
        assert_eq!(SipConfig::default().chars, CharFormat::N8);
    }

    /// Two software modems on one line, 8N1: the PNM logon and password command, with bytes
    /// above 0x7F, arrive unchanged in both directions.
    #[test]
    fn modems_pass_pnm_bytes_8n1() {
        for speed in [Speed::B1200, Speed::B300] {
            let mut pc = SoftModem::new(true, speed, CharFormat::N8);
            let mut phone = SoftModem::new(false, speed, CharFormat::N8);
            let msg = [0x02u8, 0x05, 0x02, 0x07, 0x00, 0x03, 0x02, 0x90, 0x03, 0xFF, 0x80];
            let reply = [0x07u8, 0x06, 0xA3, 0xFE];
            let (mut got_phone, mut got_pc) = (Vec::new(), Vec::new());
            let mut sent = false;
            for _ in 0..(30 * 50) {
                let a = pc.generate(160);
                let b = phone.generate(160);
                got_phone.extend(phone.receive(&a));
                got_pc.extend(pc.receive(&b));
                if !sent && pc.connected().is_some() && phone.connected().is_some() {
                    pc.send(&msg);
                    phone.send(&reply);
                    sent = true;
                }
                if got_phone.len() >= msg.len() && got_pc.len() >= reply.len() {
                    break;
                }
            }
            assert!(sent, "{speed:?}: modems never connected");
            assert_eq!(got_phone, msg, "{speed:?}: PC -> phone");
            assert_eq!(got_pc, reply, "{speed:?}: phone -> PC");
        }
    }
}
