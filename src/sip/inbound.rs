//! Taking calls: the built-in SIP modem stays registered with the SIP server while it waits, so
//! calls to the account's number (a payphone calling home) come to this computer, and answers
//! them like a modem on a phone line: `RING` while the call rings, `ATA` picks up, the software
//! modem answers in the high band and `CONNECT 300` / `CONNECT 1200` follows.

use super::msg::{
    build_response, build_sdp, new_branch, param, parse_sdp, random_hex, uri_of, Challenge, RequestSpec, SipMsg,
};
use super::softmodem::{SoftModem, Speed};
use super::{audio_sockets, AudioIn, Call, CallState, SipConfig};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

/// Seconds asked for in each registration; it's renewed at half of what the server grants.
const EXPIRES: u32 = 300;
/// A blank packet this often keeps a router's door open for the server's calls.
const KEEPALIVE: Duration = Duration::from_secs(20);
/// How long to wait before trying to register again after the server refused or didn't answer.
const RETRY: Duration = Duration::from_secs(60);

/// The registration with the SIP server.
pub(super) struct Line {
    user: String,
    password: String,
    pub(super) sock: UdpSocket,
    pub(super) host: String,
    /// The address the server sees us at (learned from its `received`/`rport`).
    pub(super) public: (String, u16),
    req: RequestSpec,
    challenge: Option<Challenge>,
    /// Password refusals in a row (a second one after signing means a wrong password).
    refusals: u32,
    pub(super) registered: bool,
    /// Seconds asked for in each registration.
    expires: u32,
    next_send: Instant,
    /// Resending an unanswered REGISTER (UDP can lose it).
    gap: Duration,
    first_try: Option<Instant>,
    next_keepalive: Instant,
    pub(super) notes: Vec<String>,
}

impl Line {
    pub(super) fn open(cfg: &SipConfig) -> Result<Line, String> {
        let host = cfg.server.trim().to_string();
        let user = cfg.user.trim().to_string();
        if host.is_empty() || user.is_empty() {
            return Err("no SIP account set up (Modem Settings)".into());
        }
        let server = (host.as_str(), cfg.port)
            .to_socket_addrs()
            .map_err(|e| format!("can't find the SIP server {host}: {e}"))?
            .find(|a| a.is_ipv4())
            .ok_or(format!("can't find the SIP server {host}"))?;
        let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| e.to_string())?;
        sock.connect(server).map_err(|e| e.to_string())?;
        sock.set_nonblocking(true).map_err(|e| e.to_string())?;
        let local = sock.local_addr().map_err(|e| e.to_string())?;
        let ip = match local.ip() {
            IpAddr::V4(v) => v.to_string(),
            other => other.to_string(),
        };
        let req = RequestSpec {
            method: "REGISTER".into(),
            uri: format!("sip:{host}"),
            from: format!("<sip:{user}@{host}>;tag={}", random_hex(10)),
            to: format!("<sip:{user}@{host}>"),
            call_id: format!("{}@{ip}", random_hex(16)),
            cseq: 0,
            contact: None,
            extra: vec![("Expires".into(), EXPIRES.to_string())],
            content_type: None,
            body: Vec::new(),
            auth: None,
        };
        Ok(Line {
            user,
            password: cfg.password.clone(),
            sock,
            host,
            public: (ip, local.port()),
            req,
            challenge: None,
            refusals: 0,
            registered: false,
            expires: EXPIRES,
            next_send: Instant::now(),
            gap: Duration::from_millis(500),
            first_try: None,
            next_keepalive: Instant::now() + KEEPALIVE,
            notes: Vec::new(),
        })
    }

    pub(super) fn contact(&self) -> String {
        format!("<sip:{}@{}:{}>", self.user, self.public.0, self.public.1)
    }

    fn send_register(&mut self, expires: u32) {
        self.req.cseq += 1;
        self.req.contact = Some(self.contact());
        self.req.extra = vec![("Expires".into(), expires.to_string())];
        let (user, password, uri) = (self.user.clone(), self.password.clone(), self.req.uri.clone());
        self.req.auth = self
            .challenge
            .as_mut()
            .map(|c| c.answer(&user, &password, "REGISTER", &uri));
        let b = self.req.render(&self.public.0, self.public.1, &new_branch());
        let _ = self.sock.send(&b);
    }

    /// Read what the server sent: answers to our registration are handled here; everything
    /// else (calls, their hang-ups, the server's checks) is returned.
    pub(super) fn poll(&mut self) -> Vec<SipMsg> {
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = self.sock.recv(&mut buf) {
            let Some(m) = SipMsg::parse(&buf[..n]) else { continue };
            if !m.is_request() && m.call_id() == self.req.call_id {
                self.on_reply(&m);
            } else {
                out.push(m);
            }
        }
        let now = Instant::now();
        if now >= self.next_send {
            let since = *self.first_try.get_or_insert(now);
            if since.elapsed() > Duration::from_secs(32) {
                self.notes.push(format!(
                    "no reply from the SIP server {} to the registration (check its name, the port and the firewall); trying again in a minute",
                    self.host
                ));
                self.registered = false;
                self.first_try = None;
                self.gap = Duration::from_millis(500);
                self.next_send = now + RETRY;
            } else {
                self.send_register(self.expires);
                self.next_send = now + self.gap;
                self.gap = (self.gap * 2).min(Duration::from_secs(4));
            }
        }
        if self.registered && now >= self.next_keepalive {
            let _ = self.sock.send(b"\r\n\r\n");
            self.next_keepalive = now + KEEPALIVE;
        }
        out
    }

    fn on_reply(&mut self, m: &SipMsg) {
        if m.cseq().0 != self.req.cseq || m.method() != "REGISTER" {
            return; // an answer to an earlier try
        }
        let status = m.status();
        let now = Instant::now();
        match status {
            100..=199 => {}
            200..=299 => {
                self.refusals = 0;
                self.first_try = None;
                self.gap = Duration::from_millis(500);
                // behind a router the server sees another address: register that one, or
                // its calls would be sent where they can't arrive
                if let Some(via) = m.header("via") {
                    if let (Some(ip), Some(port)) =
                        (param(via, "received"), param(via, "rport").and_then(|p| p.parse().ok()))
                    {
                        if (ip.as_str(), port) != (self.public.0.as_str(), self.public.1) {
                            self.public = (ip, port);
                            self.notes.push(
                                "this computer is behind a router: registering the address the server sees".into(),
                            );
                            self.next_send = now;
                            return;
                        }
                    }
                }
                let ours = self.contact();
                let granted = m
                    .header_all("contact")
                    .iter()
                    .find(|c| uri_of(c) == uri_of(&ours))
                    .and_then(|c| param(c, "expires"))
                    .or_else(|| m.header("expires").map(|e| e.trim().to_string()))
                    .and_then(|e| e.parse::<u64>().ok())
                    .unwrap_or(self.expires as u64)
                    .max(20);
                if !self.registered {
                    self.notes.push(format!(
                        "registered with {}: calls to the account's number ring here",
                        self.host
                    ));
                }
                self.registered = true;
                self.next_send = now + Duration::from_secs(granted / 2);
                self.next_keepalive = now + KEEPALIVE;
            }
            401 | 407 => {
                self.refusals += 1;
                let stale = m
                    .header(if status == 401 {
                        "www-authenticate"
                    } else {
                        "proxy-authenticate"
                    })
                    .is_some_and(|h| h.to_ascii_lowercase().contains("stale=true"));
                self.challenge = Challenge::from_response(m);
                if self.challenge.is_none() {
                    self.notes
                        .push("the SIP server asked for a login this program can't do".into());
                    self.registered = false;
                    self.next_send = now + RETRY;
                } else if self.refusals >= 2 && !stale {
                    self.notes.push(format!(
                        "the SIP server refused the account ({status} {}): check the user name and password in Modem Settings",
                        m.reason()
                    ));
                    self.registered = false;
                    self.refusals = 0;
                    self.next_send = now + RETRY;
                } else {
                    self.next_send = now; // sign it
                }
            }
            423 => {
                // the server wants longer registrations
                let min = m.header("min-expires").and_then(|v| v.trim().parse::<u32>().ok());
                self.expires = min.unwrap_or(self.expires * 2).clamp(self.expires, 3600);
                self.notes.push("the SIP server asked for a longer registration".into());
                self.next_send = now;
            }
            _ => {
                self.notes.push(format!(
                    "the SIP server refused the registration ({status} {}); trying again in a minute",
                    m.reason()
                ));
                self.registered = false;
                self.next_send = now + RETRY;
            }
        }
    }

    /// Tell the server to stop sending calls here (a registration for 0 seconds), waiting a
    /// moment for it to agree.
    pub(super) fn close(&mut self) {
        if !self.registered {
            return;
        }
        self.registered = false;
        let end = Instant::now() + Duration::from_millis(1500);
        let mut signed_again = false;
        self.send_register(0);
        let mut buf = [0u8; 8192];
        while Instant::now() < end {
            while let Ok(n) = self.sock.recv(&mut buf) {
                let Some(m) = SipMsg::parse(&buf[..n]) else { continue };
                if m.is_request() || m.call_id() != self.req.call_id || m.cseq().0 != self.req.cseq {
                    continue;
                }
                match m.status() {
                    401 | 407 if !signed_again => {
                        signed_again = true;
                        self.challenge = Challenge::from_response(&m);
                        self.send_register(0);
                    }
                    s if s >= 200 => return,
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A call that is ringing here, not answered yet.
pub(super) struct Ringing {
    pub(super) invite: SipMsg,
    /// Our tag for the call (the To tag of every answer).
    pub(super) tag: String,
    pub(super) next_ring: Instant,
    pub(super) rings: u32,
    pub(super) caller: String,
}

/// Seconds between `RING`s, as on a phone line.
pub(super) const RING_EVERY: Duration = Duration::from_secs(6);

impl Ringing {
    /// Start ringing for a new call: tell the server we got it and are ringing.
    pub(super) fn start(line: &Line, invite: SipMsg) -> Ringing {
        let tag = random_hex(10);
        let _ = line
            .sock
            .send(&build_response(&invite, 100, "Trying", None, &[], None, &[]));
        let r = Ringing {
            tag,
            next_ring: Instant::now(),
            rings: 0,
            caller: caller_of(&invite),
            invite,
        };
        r.ring_again(line);
        r
    }

    /// 180 Ringing (again, if the server sent the INVITE again).
    pub(super) fn ring_again(&self, line: &Line) {
        let _ = line.sock.send(&build_response(
            &self.invite,
            180,
            "Ringing",
            Some(&self.tag),
            &[("Contact", line.contact())],
            None,
            &[],
        ));
    }

    /// Turn the call away (the program hung up instead of answering, or it couldn't be answered).
    pub(super) fn refuse(&self, line: &Line, code: u16, reason: &str) {
        let _ = line.sock.send(&build_response(
            &self.invite,
            code,
            reason,
            Some(&self.tag),
            &[],
            None,
            &[],
        ));
    }
}

/// Who is calling, from the INVITE's From (the number, or the address).
pub(super) fn caller_of(invite: &SipMsg) -> String {
    let uri = uri_of(invite.header("from").unwrap_or(""));
    let u = uri.trim_start_matches("sip:").trim_start_matches("sips:");
    u.split('@').next().unwrap_or(u).to_string()
}

/// A 200 OK sent for a call we answered, sent again until the server acknowledges it.
pub(super) struct Answered {
    pub(super) cseq: u32,
    pub(super) ok: Vec<u8>,
    pub(super) acked: bool,
    pub(super) resend_at: Instant,
    pub(super) gap: Duration,
    pub(super) since: Instant,
}

impl Call {
    /// Pick up a ringing call: 200 OK with our audio address, then the software modem answers.
    pub(super) fn answer(cfg: &SipConfig, line: &Line, r: &Ringing, speed: Speed) -> Result<Call, (u16, String)> {
        let inv = &r.invite;
        let sdp = parse_sdp(&inv.body).ok_or((488, "the call came without audio details".to_string()))?;
        if !sdp.payloads.contains(&0) {
            return Err((488, "the caller doesn't offer G.711 u-law audio".into()));
        }
        let remote_rtp: Option<SocketAddr> = format!("{}:{}", sdp.addr, sdp.port).parse().ok();
        let sip = line.sock.try_clone().map_err(|e| (500, e.to_string()))?;
        let (rtp, rtcp) = audio_sockets().map_err(|e| (500, e.to_string()))?;
        rtp.set_nonblocking(true).map_err(|e| (500, e.to_string()))?;
        let rtp_port = rtp.local_addr().map_err(|e| (500, e.to_string()))?.port();
        let their_from = inv.header("from").unwrap_or("").to_string();
        let our_to = inv.header("to").unwrap_or("").to_string();
        let remote_target = inv
            .header("contact")
            .map(uri_of)
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| uri_of(&their_from));
        let contact = line.contact();
        // the call as seen from our side: requests we send in it (BYE) go from us to the caller
        let dialog = RequestSpec {
            method: "INVITE".into(),
            uri: remote_target.clone(),
            from: format!("{our_to};tag={}", r.tag),
            to: their_from,
            call_id: inv.call_id(),
            cseq: 1,
            contact: Some(contact.clone()),
            extra: Vec::new(),
            content_type: None,
            body: Vec::new(),
            auth: None,
        };
        let body = build_sdp(&line.public.0, rtp_port, 0, false, 1);
        let ok = build_response(
            inv,
            200,
            "OK",
            Some(&r.tag),
            &[("Contact", contact)],
            Some("application/sdp"),
            &body,
        );
        let _ = sip.send(&ok);
        let now = Instant::now();
        Ok(Call {
            cfg: cfg.clone(),
            sip,
            rtp,
            rtcp,
            next_report: now,
            heard: None,
            host: line.host.clone(),
            public: line.public.clone(),
            invite: dialog,
            branch: new_branch(),
            to_tag: None,
            remote_target,
            // the caller's proxies, in the order they're listed (RFC 3261, 12.1.1)
            routes: inv.header_all("record-route"),
            remote_rtp,
            state: CallState::Up,
            authorized: true,
            started: now,
            timeout: Duration::from_secs(60),
            modem: SoftModem::new(false, speed, cfg.chars),
            next_frame: now,
            seq: 0,
            stamp: 0,
            ssrc: u32::from_str_radix(&random_hex(8), 16).unwrap_or(1),
            received: Vec::new(),
            notes: vec![format!("answered the call from {}; modems training", r.caller)],
            audio: AudioIn::default(),
            challenge: None,
            resend_at: now,
            resend_gap: Duration::from_millis(500),
            server_replied: true,
            said_ringing: true,
            feed_only: true,
            answered: Some(Answered {
                cseq: inv.cseq().0,
                ok,
                acked: false,
                resend_at: now + Duration::from_millis(500),
                gap: Duration::from_millis(500),
                since: now,
            }),
            voice: None,
        })
    }
}
