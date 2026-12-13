//! Real calls to payphones: turning the command list into PNM operations, running one call
//! at a time (poll lists queue behind), and saving what the phone reported.

use crate::app::App;
use crate::link::{self, CallSetup, Connection, LinkEvent, Op, Report};
use crate::model::*;
use crate::state::{CallJob, QueuedCall};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// PNM's call-count categories in the order of `CallCounts::rows`.
fn counts_from(cats: [u32; 8]) -> CallCounts {
    CallCounts {
        local_coin: cats[0],
        other_coin: cats[1],
        zero_plus: cats[2],
        zero_minus: cats[3],
        dial_around: cats[4],
        debit_card: cats[5],
        dataport: cats[6],
        other: cats[7],
    }
}

/// The SIP account the built-in modem calls from, as typed in Modem Settings.
pub fn sip_account(s: &Settings) -> Result<crate::sip::SipConfig, String> {
    if s.sip_server.trim().is_empty() || s.sip_user.trim().is_empty() {
        return Err("No SIP account: fill in the SIP server and user name in Modem Settings".into());
    }
    Ok(crate::sip::SipConfig {
        server: s.sip_server.trim().to_string(),
        port: if s.sip_port == 0 { 5060 } else { s.sip_port },
        user: s.sip_user.trim().to_string(),
        password: s.sip_password.clone(),
        ..Default::default()
    })
}

impl Db {
    /// What the modem dials for a phone.
    pub fn dial_target(&self, p: &Phone) -> String {
        if !p.dial_target.trim().is_empty() {
            return p.dial_target.trim().to_string();
        }
        let prefix = self.site(p.site_id).map(|s| s.dial_prefix.clone()).unwrap_or_default();
        let digits: String = p.ani.chars().filter(|c| c.is_ascii_digit()).collect();
        format!("{}{}", prefix.trim(), digits)
    }

    pub fn call_setup(&self, p: &Phone) -> CallSetup {
        let s = &self.settings;
        let kx = p.model.starts_with("KX");
        let init = if kx { &s.init_kx } else { &s.init_series5 };
        CallSetup {
            connection: s.connection.or_serial(),
            sip: sip_account(s),
            serial_port: s.comm_port.clone(),
            baud: s.baud,
            tcp_addr: s.tcp_addr.clone(),
            init: init
                .split(';')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect(),
            dial_command: s.dial_prefix.clone(),
            target: self.dial_target(p),
            connect_timeout: s.timeout_secs,
            station_id: p.phone_id.clone(),
            password: p.password.clone(),
            ani: p.ani.clone(),
            set_clock: s.clock_at_logon,
            codes: s.pnm_codes.clone(),
        }
    }
}

/// The speed-dial file to send a phone: the .S94 file attached to its Speed Dial
/// configuration file, or one built from the file's rows (code *20-*69 -> number), with
/// notes on rows left out.
pub fn speed_dial_bytes(f: &ConfigFile) -> Result<(Vec<u8>, Vec<String>), String> {
    {
        if !f.binary_path.trim().is_empty() {
            return std::fs::read(f.binary_path.trim())
                .map(|b| (b, vec![]))
                .map_err(|e| format!("could not read {}: {e}", f.binary_path.trim()));
        }
        let mut entries: Vec<(u32, Vec<u8>)> = Vec::new();
        let mut notes = Vec::new();
        for (code, number) in &f.rows {
            if code.trim().is_empty() && number.trim().is_empty() {
                continue;
            }
            let Some(c) = link::speed_code(code) else {
                notes.push(format!("code \"{code}\" left out: speed dial codes are *20 to *69"));
                continue;
            };
            // the number is everything up to the first letter-only word ("800-555-0100 Repair")
            let dial: String = number
                .split_whitespace()
                .take_while(|w| !w.chars().any(|c| c.is_alphabetic()))
                .collect();
            match link::speed_digits(&dial) {
                Ok(d) if d.is_empty() => notes.push(format!("*{c} left out: no number")),
                Ok(d) => {
                    if entries.iter().any(|e| e.0 == c) {
                        notes.push(format!("*{c} appears twice; the first one is sent"));
                    } else {
                        entries.push((c, d));
                    }
                }
                Err(e) => notes.push(format!("*{c} left out: {e}")),
            }
        }
        if entries.is_empty() {
            return Err("the file has no speed dials for codes *20 to *69".into());
        }
        Ok((link::speed_dial_file(&entries), notes))
    }
}

/// The program (firmware update) file attached to a Program configuration file, checked as
/// PNM and the phone check it: a program header, the model code for this phone's model and,
/// when the phone's version is known, the same major version (the firmware refuses others).
pub fn program_bytes(f: &ConfigFile, model: &str, phone_version: &str) -> Result<(Vec<u8>, link::ProgramInfo), String> {
    let path = f.binary_path.trim();
    if path.is_empty() {
        return Err("no program file attached (Configuration > Program)".into());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("could not read {path}: {e}"))?;
    let info = link::program_info(&bytes)?;
    if !info.problems.is_empty() {
        return Err(info.problems.join("; "));
    }
    match link::program_model_code(model) {
        Some(code) if code != info.model_code => {
            return Err(format!(
                "it is for model code {}, but a {model} needs {code}",
                info.model_code
            ))
        }
        Some(_) => {}
        None => {
            return Err(format!(
                "it isn't known which program files a {model} takes (Series 5 phones take LP, KX-5502 KX)"
            ))
        }
    }
    let major = phone_version.trim().get(0..2).unwrap_or("");
    if major.len() == 2 && major.chars().all(|c| c.is_ascii_digit()) && major != &info.version[0..2] {
        return Err(format!(
            "it is version {}, but the phone runs {}; the phone takes only programs of its own major version",
            info.version,
            phone_version.trim()
        ));
    }
    Ok((bytes, info))
}

/// A random wait between calls, as set in Modem Settings.
pub fn call_gap(s: &Settings) -> Duration {
    let lo = s.redial_min.min(s.redial_max) as u64 * 1000;
    let hi = s.redial_min.max(s.redial_max) as u64 * 1000;
    let r = u64::from_str_radix(&crate::sip::msg::random_hex(8), 16).unwrap_or(0);
    Duration::from_millis(lo + r % (hi - lo + 1))
}

/// How many times a call is dialed again when it finds the line busy. Those tries don't count
/// against "redial up to" in Modem Settings: the phone holds its line for about 30 s after a
/// download stopped by a bad line, so a busy line usually means it's still hanging up.
pub const BUSY_TRIES: u32 = 10;

/// Whether a failed call may be dialed again, after `redials` redials and `busy` busy lines.
pub fn may_redial(s: &Settings, rep: &link::Report, redials: u32, busy: u32) -> bool {
    if rep.busy {
        busy < BUSY_TRIES
    } else {
        redials < s.redial_tries
    }
}

/// The wait before dialing again: Modem Settings' wait, but at least as long as the call
/// asks (`Report::redial_after`) plus a few random seconds.
pub fn redial_gap(s: &Settings, rep: &link::Report) -> Duration {
    let gap = call_gap(s);
    if rep.redial_after == 0 {
        return gap;
    }
    let least = Duration::from_secs(rep.redial_after) + Duration::from_millis(gap.as_millis() as u64 % 5000);
    gap.max(least)
}

/// How many call logs to keep.
const CALL_LOGS_KEPT: usize = 200;

/// Keep a call's log as a text file, and drop the oldest ones.
fn keep_call_log(ani: &str, lines: &[String]) -> std::io::Result<()> {
    let dir = Db::call_log_dir();
    std::fs::create_dir_all(&dir)?;
    let digits: String = ani.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let name = format!("{} {digits}.txt", chrono::Local::now().format("%Y-%m-%d %H%M%S"));
    std::fs::write(dir.join(name), lines.join("\r\n") + "\r\n")?;
    let mut old: Vec<_> = std::fs::read_dir(&dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "txt"))
        .collect();
    old.sort(); // the names start with the date and time
    let extra = old.len().saturating_sub(CALL_LOGS_KEPT);
    for p in &old[..extra] {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

impl Db {
    /// Turn the command names into the operations of one call, with notes for what can't be sent.
    pub fn ops_for(&self, p: &Phone, commands: &[String], raw: Option<u8>) -> (Vec<Op>, Vec<String>) {
        let has = |name: &str| commands.iter().any(|c| c.starts_with(name));
        let mut ops = Vec::new();
        let mut notes = Vec::new();
        if has("Get Software Versions") || has("Get RAM Image") {
            ops.push(Op::Versions);
        }
        if has("Get Alarms") || has("Get Cashbox") || has("Get Call Counts") || has("Get RAM Image") {
            ops.push(Op::Status);
        }
        if has("Get Call Counts") {
            ops.push(Op::Counters);
        }
        if has("Retrieve Call Records") {
            ops.push(Op::Smdr);
        }
        if has("Set Date/Time") {
            // As PNM does: the logon message carries this computer's time and has the phone
            // set its clock; the clock is then read back to check it.
            ops.push(Op::SetTime);
        }
        let mut sent_file = false;
        if has("Download Speed Dial") {
            match p.files.get("Speed Dial").and_then(|n| {
                self.config_files
                    .iter()
                    .find(|f| f.kind == "Speed Dial" && &f.name == n)
            }) {
                Some(f) => match speed_dial_bytes(f) {
                    Ok((bytes, file_notes)) => {
                        notes.extend(file_notes.into_iter().map(|n| format!("Speed Dial {}: {n}", f.name)));
                        ops.push(Op::SendSpeedDial {
                            name: f.name.clone(),
                            bytes,
                        });
                        sent_file = true;
                    }
                    Err(e) => notes.push(format!("Speed Dial: file {} not sent: {e}", f.name)),
                },
                None => notes.push("Speed Dial: no speed dial file is assigned to this phone".into()),
            }
        }
        if has("Download Rates") {
            match p
                .files
                .get("Rates")
                .and_then(|n| self.config_files.iter().find(|f| f.kind == "Rates" && &f.name == n))
            {
                Some(f) if !f.binary_path.trim().is_empty() => match std::fs::read(f.binary_path.trim()) {
                    Ok(bytes) => {
                        ops.push(Op::SendRates {
                            name: f.name.clone(),
                            bytes,
                        });
                        sent_file = true;
                    }
                    Err(e) => notes.push(format!("Rates: could not read {}: {e}", f.binary_path)),
                },
                Some(f) => notes.push(format!(
                    "Rates: file {} has no .R94 file attached (Configuration > Rate Files)",
                    f.name
                )),
                None => notes.push("Rates: no rate file is assigned to this phone".into()),
            }
        }
        let mut program = None;
        if has("Download Program") {
            match p
                .files
                .get("Program")
                .and_then(|n| self.config_files.iter().find(|f| f.kind == "Program" && &f.name == n))
            {
                Some(f) => match program_bytes(f, &p.model, &p.pgm_ver) {
                    Ok((bytes, info)) => {
                        for w in &info.warnings {
                            notes.push(format!("Program {}: {w}", f.name));
                        }
                        program = Some(Op::SendProgram {
                            name: f.name.clone(),
                            bytes,
                            phone_version: p.pgm_ver.clone(),
                        });
                    }
                    Err(e) => notes.push(format!("Program: file {} not sent: {e}", f.name)),
                },
                None => notes.push("Program: no program file is assigned to this phone".into()),
            }
        }
        if has("Download Voice") {
            match p
                .files
                .get("Voice")
                .and_then(|n| self.config_files.iter().find(|f| f.kind == "Voice" && &f.name == n))
            {
                Some(f) if !f.binary_path.trim().is_empty() => match std::fs::read(f.binary_path.trim()) {
                    Ok(bytes) => match link::memory_file_info(&bytes) {
                        Ok(i) if i.problems.is_empty() => {
                            for w in &i.warnings {
                                notes.push(format!("Voice {}: {w}", f.name));
                            }
                            // PNM doesn't store after a voice file: it lands in the battery RAM as is
                            ops.push(Op::SendVoice {
                                name: f.name.clone(),
                                bytes,
                            });
                        }
                        Ok(i) => notes.push(format!("Voice: file {} not sent: {}", f.name, i.problems.join("; "))),
                        Err(e) => notes.push(format!("Voice: file {} not sent: {e}", f.name)),
                    },
                    Err(e) => notes.push(format!("Voice: could not read {}: {e}", f.binary_path)),
                },
                Some(f) => notes.push(format!(
                    "Voice: file {} has no PNM voice file attached (Configuration > Voice Files makes a branding \
                     file from a recording)",
                    f.name
                )),
                None => notes.push("Voice: no voice file is assigned to this phone".into()),
            }
        }
        for c in commands {
            if !command_works(c) {
                notes.push(format!(
                    "{c}: not sent - this file's format for the phone isn't known yet"
                ));
            }
        }
        if has("Set Totalizer") {
            match p.new_totalizer {
                Some(v) if (0.0..=link::TOTALIZER_LIMIT).contains(&v) => {
                    ops.push(Op::SetTotalizer((v / 0.05).round() as u32));
                }
                Some(v) => notes.push(format!("Set Totalizer: not sent - ${v:.2} isn't a likely amount")),
                None => notes.push("Set Totalizer: not sent - no amount was entered (Dial Payphone window)".into()),
            }
        }
        if has("Set Call Home") {
            let s = &self.settings;
            match (
                link::host_number_field(&s.call_home_number),
                link::parse_alarm_list(&s.call_home_alarms),
            ) {
                (Ok(_), Ok(alarms)) => ops.push(Op::SetCallHome {
                    number: s.call_home_number.chars().filter(|c| c.is_ascii_digit()).collect(),
                    alarms,
                }),
                (Err(e), _) => notes.push(format!(
                    "Set Call Home: not sent - {e} (fill in \"Phones call home to\" in Modem Settings)"
                )),
                (_, Err(e)) => notes.push(format!("Set Call Home: not sent - {e} (Modem Settings)")),
            }
        }
        if has("Clear Alarms") {
            ops.push(Op::ClearAlarms);
        }
        if has("Get RAM Image") {
            ops.push(Op::RamImage);
        }
        if sent_file || has("Store Settings") {
            ops.push(Op::Store);
        }
        if let Some(r) = raw {
            ops.push(Op::Raw(r));
        }
        if let Some(op) = program {
            // read the version first (PNM patches it into the header for older phones); the
            // phone restarts into the new program, so the program goes last
            if !ops.iter().any(|o| matches!(o, Op::Versions)) {
                ops.insert(0, Op::Versions);
            }
            ops.push(op);
        }
        (ops, notes)
    }
}

impl Db {
    /// The modem settings for waiting for calls home (no phone yet: the caller says who it is).
    pub fn answer_setup(&self) -> CallSetup {
        let s = &self.settings;
        CallSetup {
            connection: s.connection.or_serial(),
            sip: sip_account(s),
            serial_port: s.comm_port.clone(),
            baud: s.baud,
            tcp_addr: s.tcp_addr.clone(),
            init: s
                .init_series5
                .split(';')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect(),
            dial_command: String::new(),
            target: String::new(),
            connect_timeout: s.timeout_secs,
            station_id: String::new(),
            password: String::new(),
            ani: String::new(),
            set_clock: s.clock_at_logon,
            codes: s.pnm_codes.clone(),
        }
    }

    /// Every saved phone with a Phone ID, as a call home finds it, with what to do when it calls.
    pub fn home_phones(&self) -> Vec<link::HomePhone> {
        let cmds: Vec<String> = CALL_HOME_COMMANDS.iter().map(|c| c.to_string()).collect();
        self.phones
            .iter()
            .filter(|p| !p.phone_id.trim().is_empty())
            .map(|p| link::HomePhone {
                station_id: p.phone_id.clone(),
                ani: p.ani.clone(),
                password: p.password.clone(),
                ops: self.ops_for(p, &cmds, None).0,
            })
            .collect()
    }
}

/// What the program does when a phone calls home: read its alarms (which tells it they were
/// reported, clearing the ones that called), its cashbox and its call counts. Call records
/// aren't read: the phone erases them once read, so they wait for a poll that asks.
pub const CALL_HOME_COMMANDS: &[&str] = &["Get Alarms", "Get Cashbox Totals", "Get Call Counts"];
/// The status line while the modem waits for the line to ring.
const WAITING_STATUS: &str = "Waiting for a phone to call home";

impl App {
    /// Put a call in line; it starts when the modem is free. Waiting for calls home stops for
    /// it and starts again after.
    pub fn queue_call(&mut self, ani: &str, commands: Vec<String>, raw: Option<u8>, source: &str) {
        self.dial.queue.push_back(QueuedCall {
            ani: ani.to_string(),
            commands,
            raw,
            source: source.to_string(),
            redials: 0,
            busy: 0,
        });
        if let Some(j) = &self.dial.job {
            if j.home && j.idle {
                j.cancel.store(true, Ordering::Relaxed);
            }
        }
        self.start_next_call();
    }

    /// Start (or stop) keeping the modem waiting for phones that call home.
    pub fn wait_for_calls_home(&mut self, on: bool) {
        if !on {
            self.dial.waiting_home = false;
            if let Some(j) = &self.dial.job {
                if j.home {
                    j.cancel.store(true, Ordering::Relaxed);
                    self.dial.status = "Stopping the wait for calls home...".into();
                }
            }
            return;
        }
        if let Some(why) = link::answer_refusal(&self.db.answer_setup()) {
            self.message(why);
            return;
        }
        if self.db.home_phones().is_empty() {
            self.message(
                "No saved phone has a Phone ID, so a phone that calls home couldn't be recognised. \
                 Fill in the Phone ID (the phone's station id) in the phone's details.",
            );
            return;
        }
        self.dial.waiting_home = true;
        self.dial.log.push(format!(
            "--- {} waiting for calls home on the {} ---",
            now_stamp(),
            self.db.settings.connection.label().to_lowercase()
        ));
        self.start_next_call();
    }

    /// The modem is free and nothing is in line: wait for a call home.
    fn start_answering(&mut self) {
        let setup = self.db.answer_setup();
        let phones = self.db.home_phones();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        link::spawn_answer(setup, phones, tx, cancel.clone());
        self.dial.status = WAITING_STATUS.into();
        self.dial.job = Some(CallJob {
            ani: String::new(),
            commands: CALL_HOME_COMMANDS.iter().map(|c| c.to_string()).collect(),
            raw: None,
            source: "call home".into(),
            redials: 0,
            busy: 0,
            log: vec![format!("--- {} waiting for a call home ---", now_stamp())],
            rx,
            cancel,
            started: Instant::now(),
            home: true,
            idle: true,
        });
    }

    pub fn start_next_call(&mut self) {
        if self.dial.job.is_some() {
            return;
        }
        if self.dial.queue.is_empty() && self.dial.waiting_home {
            if self.dial.next_call_at.is_some_and(|at| at > Instant::now()) {
                return;
            }
            self.dial.next_call_at = None;
            return self.start_answering();
        }
        let Some(next) = self.dial.queue.front() else { return };
        if let Some(at) = self.dial.next_call_at {
            let left = at.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                let secs = left.as_secs() + 1;
                self.dial.status = if next.redials > 0 || next.busy > 0 {
                    format!(
                        "Redialing {} in {secs} s (redial {} of {}{})",
                        next.ani,
                        next.redials,
                        self.db.settings.redial_tries,
                        if next.busy > 0 {
                            format!("; busy {} times", next.busy)
                        } else {
                            String::new()
                        }
                    )
                } else {
                    format!("Calling {} in {secs} s", next.ani)
                };
                return;
            }
            self.dial.next_call_at = None;
        }
        let Some(q) = self.dial.queue.pop_front() else { return };
        let Some(p) = self.db.phone(&q.ani).cloned() else {
            self.message(format!("{}: no such phone", q.ani));
            return self.start_next_call();
        };
        let mut setup = self.db.call_setup(&p);
        // a voice telemetry call: keys and listening instead of a modem
        if let Some(action) = q.commands.first().and_then(|c| crate::telemetry::action(c)) {
            let line = format!("--- {} {} ({}: {}) ---", now_stamp(), p.ani, q.source, action.name);
            let dialing = format!("Dialing {} through the built-in SIP modem (voice call)", setup.target);
            self.dial.log.push(line.clone());
            self.dial.log.push(dialing.clone());
            let (tx, rx) = std::sync::mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            crate::telemetry::spawn(setup, p.bypass.clone(), action, tx, cancel.clone());
            self.dial.status = format!("Voice telemetry call to {}", p.ani);
            self.dial.job = Some(CallJob {
                ani: p.ani.clone(),
                commands: q.commands,
                raw: None,
                source: q.source,
                redials: q.redials,
                busy: q.busy,
                log: vec![line, dialing],
                rx,
                cancel,
                started: Instant::now(),
                home: false,
                idle: false,
            });
            return;
        }
        let (ops, notes) = self.db.ops_for(&p, &q.commands, q.raw);
        if ops.iter().any(|o| matches!(o, Op::SetTime)) {
            setup.set_clock = true;
        }
        let again = if q.redials > 0 || q.busy > 0 {
            format!(", redial {} (busy {})", q.redials, q.busy)
        } else {
            String::new()
        };
        let mut log = vec![
            format!("--- {} {} ({}{again}) ---", now_stamp(), p.ani, q.source),
            format!(
                "Dialing {}{} through {}",
                setup.dial_command,
                setup.target,
                setup.connection.label()
            ),
        ];
        log.extend(notes.iter().map(|n| format!("Note: {n}")));
        self.dial.log.extend(log.iter().cloned());
        if ops.is_empty() {
            self.dial.log.push("Nothing to send to the phone".into());
            self.dial.status = "Nothing to send".into();
            return self.start_next_call();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        link::spawn_call(setup, ops, tx, cancel.clone());
        self.dial.status = format!("Calling {}", p.ani);
        self.dial.job = Some(CallJob {
            ani: p.ani.clone(),
            commands: q.commands,
            raw: q.raw,
            source: q.source,
            redials: q.redials,
            busy: q.busy,
            log,
            rx,
            cancel,
            started: std::time::Instant::now(),
            home: false,
            idle: false,
        });
    }

    pub fn cancel_calls(&mut self) {
        self.dial.queue.clear();
        self.dial.waiting_home = false;
        if let Some(j) = &self.dial.job {
            j.cancel.store(true, Ordering::Relaxed);
            self.dial.status = "Cancelling...".into();
        } else {
            self.dial.status = "Cancelled".into();
        }
    }

    /// Called every frame: read what the call thread reports.
    pub fn poll_call(&mut self, ctx: &eframe::egui::Context) {
        let mut done = None;
        if let Some(j) = &mut self.dial.job {
            while let Ok(ev) = j.rx.try_recv() {
                match ev {
                    LinkEvent::Log(l) => {
                        j.log.push(l.clone());
                        self.dial.log.push(l);
                    }
                    LinkEvent::Status(s) => {
                        if j.home {
                            j.idle = s == WAITING_STATUS || s == "Initializing modem";
                        }
                        self.dial.status = s;
                    }
                    LinkEvent::Done(r) => done = Some(*r),
                }
            }
            ctx.request_repaint_after(Duration::from_millis(
                if self.dial.job.as_ref().is_some_and(|j| j.idle) {
                    500
                } else {
                    100
                },
            ));
        } else if !self.dial.queue.is_empty() || self.dial.waiting_home {
            self.start_next_call();
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if self.dial.log.len() > 3000 {
            let cut = self.dial.log.len() - 3000;
            self.dial.log.drain(..cut);
        }
        if let Some(rep) = done {
            if self.dial.job.as_ref().is_some_and(|j| j.home) {
                let job = self.dial.job.take().unwrap();
                self.call_home_done(job, rep);
                self.save();
                return self.start_next_call();
            }
            let job = self.dial.job.take().unwrap();
            let secs = job.started.elapsed().as_secs();
            let mut log = job.log;
            log.push(format!("Result: {} ({secs} s)", rep.result));
            if let Err(e) = keep_call_log(&job.ani, &log) {
                self.dial.log.push(format!("Couldn't save this call's log: {e}"));
            }
            self.apply_report(&job.ani, &job.commands, &rep, secs);
            let extra = if rep.stored == Some(false) {
                " - the phone did not store the new settings in its EEPROM (see the log)"
            } else {
                ""
            };
            self.message(format!("Call to {} ({}): {}{extra}", job.ani, job.source, rep.result));
            self.dial.status = format!("Ready ({})", rep.result);
            let s = &self.db.settings;
            let redial = rep.worth_redialing
                && may_redial(s, &rep, job.redials, job.busy)
                && !job.cancel.load(Ordering::Relaxed);
            // a SIP provider turns calls away when they come too fast, so every call waits a bit
            if redial || s.connection == Connection::Sip {
                self.dial.next_call_at = Some(Instant::now() + redial_gap(s, &rep));
            }
            if redial {
                let (redials, busy) = if rep.busy {
                    (job.redials, job.busy + 1)
                } else {
                    (job.redials + 1, job.busy)
                };
                self.dial.queue.push_front(QueuedCall {
                    ani: job.ani,
                    commands: job.commands,
                    raw: job.raw,
                    source: job.source,
                    redials,
                    busy,
                });
            }
            self.dial.last_report = Some(rep);
            self.save();
            self.start_next_call();
        }
    }

    /// A call-home job ended: save what the phone reported under the phone that called. Waiting
    /// goes on (`start_next_call`) unless it was stopped, or the modem couldn't be used at all.
    fn call_home_done(&mut self, mut job: CallJob, rep: Report) {
        let cancelled = job.cancel.load(Ordering::Relaxed);
        if !rep.connected {
            if cancelled {
                // stopped while waiting: for a call put in line, or by the user
                if !self.dial.waiting_home {
                    self.dial.status = "Ready (stopped waiting for calls home)".into();
                    self.dial.log.push("Stopped waiting for calls home".into());
                }
            } else {
                // the modem couldn't be opened or stopped answering: don't keep retrying it
                self.dial.waiting_home = false;
                self.dial.status = format!("Ready ({})", rep.result);
                self.message(format!("Stopped waiting for calls home: {}", rep.result));
            }
            return;
        }
        let secs = job.started.elapsed().as_secs();
        job.log.push(format!("Result: {} ({secs} s)", rep.result));
        let who = rep.caller_ani.clone().unwrap_or_default();
        let name = if who.is_empty() {
            format!("call home {}", rep.caller_id.clone().unwrap_or_default())
        } else {
            who.clone()
        };
        if let Err(e) = keep_call_log(&name, &job.log) {
            self.dial.log.push(format!("Couldn't save this call's log: {e}"));
        }
        let text = match (&rep.caller_id, who.is_empty()) {
            (Some(_), false) => {
                let mut cmds = vec!["Call Home".to_string()];
                cmds.extend(job.commands.iter().cloned());
                self.apply_report(&who, &cmds, &rep, secs);
                self.set_active(&who);
                self.dial.ani = Some(who.clone());
                format!("Phone {who} called home: {}", rep.result)
            }
            (Some(id), true) => format!("A phone with station id {id} called home: {}", rep.result),
            (None, _) => format!("A call came in, but it wasn't a phone calling home: {}", rep.result),
        };
        self.message(text);
        self.dial.status = if self.dial.waiting_home {
            WAITING_STATUS.into()
        } else {
            format!("Ready ({})", rep.result)
        };
        self.dial.last_report = Some(rep);
        // the phone keeps its line a moment after the call; let the modem settle before waiting again
        self.dial.next_call_at = Some(Instant::now() + Duration::from_secs(3));
    }

    /// Save what a real call brought back, as PNM does after a contact.
    pub fn apply_report(&mut self, ani: &str, commands: &[String], rep: &Report, _secs: u64) {
        let id = self.db.new_id();
        let mut c = Contact {
            id,
            ani: ani.to_string(),
            time: now_stamp(),
            result: if rep.logged_on {
                rep.result.clone()
            } else if rep.connected {
                format!("Connected, not logged on: {}", rep.result)
            } else {
                rep.result.clone()
            },
            commands: commands.to_vec(),
            ..Default::default()
        };
        if let Some(cn) = &rep.counters {
            c.counts = counts_from(link::counter_categories(cn));
        }
        let today = today();
        // Named from the Elcotel alarm table; alarm 4 (raised at every start-up) is left out,
        // as PNM Plus does.
        let alarm_names: Vec<String> = rep
            .status
            .as_ref()
            .map(|s| {
                s.alarms
                    .iter()
                    .filter(|a| **a != STARTUP_ALARM)
                    .map(|a| alarm_text(*a))
                    .collect()
            })
            .unwrap_or_default();
        c.alarms = alarm_names.clone();
        let mut new_records = Vec::new();
        if let Some(p) = self.db.phone_mut(ani) {
            if rep.logged_on {
                p.last_contact = c.time.clone();
            }
            if let Some(v) = &rep.versions {
                if !v.program.is_empty() {
                    p.pgm_ver = v.program.clone();
                }
                if !v.chip.is_empty() {
                    p.rom_ver = v.chip.clone();
                }
                // a phone that was never given a serial number answers all zeros
                if v.serial.chars().any(|c| c != '0') {
                    p.serial = v.serial.clone();
                }
            }
            if let Some(s) = &rep.status {
                p.cashbox = s.cashbox;
                p.last_collected = s.last_collected;
                if s.totalizer_is_set() {
                    p.totalizer = s.totalizer;
                }
            }
            if let Some(v) = rep.totalizer_set {
                p.totalizer = v;
                p.new_totalizer = None;
            }
            if let Some(b) = &rep.ram_image {
                p.ram_block = link::hex(b);
                p.ram_block_time = c.time.clone();
            }
            if let Some(name) = &rep.rates_sent {
                p.file_dates.insert("Rates".into(), today.clone());
                p.files.insert("Rates".into(), name.clone());
            }
            if let Some(name) = &rep.speed_dial_sent {
                p.file_dates.insert("Speed Dial".into(), today.clone());
                p.files.insert("Speed Dial".into(), name.clone());
            }
            if let Some(name) = &rep.program_sent {
                p.file_dates.insert("Program".into(), today.clone());
                p.files.insert("Program".into(), name.clone());
            }
            if let Some(name) = &rep.voice_sent {
                p.file_dates.insert("Voice".into(), today.clone());
                p.files.insert("Voice".into(), name.clone());
            }
            if (rep.rates_sent.is_some() || rep.speed_dial_sent.is_some()) && rep.stored == Some(true) {
                p.needs_update = false;
            }
            c.totalizer = p.totalizer;
            c.cashbox = p.cashbox;
            for r in &rep.smdr {
                new_records.push(CallRecord {
                    ani: ani.to_string(),
                    date: r.date.clone(),
                    call_type: format!(
                        "{} (type {})",
                        link::record_type_name(r.call_type, &r.dialed),
                        r.call_type
                    ),
                    dialed: r.dialed.clone(),
                    duration_secs: r.duration_secs,
                    coin: r.price as f64 / 100.0,
                });
            }
        }
        self.db.call_records.extend(new_records);
        for a in alarm_names {
            let open = self
                .db
                .alarms
                .iter()
                .any(|x| x.ani == ani && !x.handled && x.description == a);
            if !open {
                let aid = self.db.new_id();
                self.db.alarms.push(Alarm {
                    id: aid,
                    ani: ani.to_string(),
                    time: c.time.clone(),
                    description: a,
                    handled: false,
                    handled_note: String::new(),
                });
            }
        }
        self.db.contacts.push(c.clone());
        self.dial.result = Some(c);
    }

    /// Ask the modem who it is, without dialing (Modem settings > Test).
    pub fn test_modem(&mut self) {
        let s = &self.cfg.settings;
        let setup = CallSetup {
            connection: s.connection.or_serial(),
            sip: sip_account(s),
            serial_port: s.comm_port.clone(),
            baud: s.baud,
            tcp_addr: s.tcp_addr.clone(),
            init: vec![],
            dial_command: String::new(),
            target: String::new(),
            connect_timeout: 5,
            station_id: String::new(),
            password: String::new(),
            ani: String::new(),
            set_clock: false,
            codes: s.pnm_codes.clone(),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        self.cfg.modem_test.lines = vec![format!("Testing {}...", setup.connection.label())];
        if setup.connection == Connection::Sip {
            self.cfg.modem_test.lines.push(match &setup.sip {
                Ok(c) => format!("SIP account {}@{}:{} (characters 8N1)", c.user, c.server, c.port),
                Err(e) => e.clone(),
            });
        }
        self.cfg.modem_test.running = Some(rx);
        std::thread::spawn(move || {
            if setup.connection == Connection::Sip {
                // the built-in modem always answers; what can be wrong is the account
                if let Ok(c) = &setup.sip {
                    let _ = tx.send(format!("> asking {}:{}", c.server, c.port));
                    let _ = tx.send(match crate::sip::check_account(c) {
                        Ok(m) => format!("OK: {m}. Calls are placed the same way."),
                        Err(e) => format!("Problem: {e}"),
                    });
                }
                let _ = tx.send("done".into());
                return;
            }
            let mut w = match link::open_wire(&setup) {
                Ok(w) => w,
                Err(e) => {
                    let _ = tx.send(e);
                    let _ = tx.send("done".into());
                    return;
                }
            };
            for cmd in ["AT", "ATI3", "AT+SIPREG?", "AT+SIPMODE?"] {
                let _ = tx.send(format!("> {cmd}"));
                if w.send(format!("{cmd}\r").as_bytes()).is_err() {
                    let _ = tx.send("could not write to the modem".into());
                    break;
                }
                let mut got = Vec::new();
                let end = std::time::Instant::now() + std::time::Duration::from_millis(1500);
                while std::time::Instant::now() < end {
                    match w.recv(std::time::Duration::from_millis(150)) {
                        Ok(b) => got.extend(b),
                        Err(e) => {
                            let _ = tx.send(e.to_string());
                            break;
                        }
                    }
                    let t = String::from_utf8_lossy(&got);
                    if t.contains("OK") || t.contains("ERROR") {
                        break;
                    }
                }
                let t = String::from_utf8_lossy(&got).replace('\r', "").trim().to_string();
                let _ = tx.send(if t.is_empty() { "(no answer)".into() } else { t });
            }
            let _ = tx.send("done".into());
        });
    }
}
