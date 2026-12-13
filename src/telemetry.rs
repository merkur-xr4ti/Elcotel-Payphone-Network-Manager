//! Remote voice telemetry: a plain voice call to the payphone, made with the built-in SIP
//! modem. The phone answers with its modem; when no modem answers back it gives up and waits
//! for keys. The program then keys the owner bypass code (`#` and register 400) and a register
//! number, as a person would on a touch-tone phone, and the phone speaks the register's value.
//! Keying `**` (or `*`, a value and `*`) right after an on/off register flips it. Everything the
//! phone says is saved as a recording to listen to.
//!
//! Checked on the emulated 05.09.00 board: the phone needs option 104 (remote voice telemetry,
//! on in the factory settings); register 170 is option switch 170 (battery RAM C248 bit 6,
//! branding before 0+ calls the rate file puts in its third category, InterLATA); each `**` or `*1*` after it flips the bit (it was off on a new
//! board); register 968 plays the branding message and 971 erases it. Not tried on a real phone
//! yet.

use crate::link::{CallSetup, Connection, LinkEvent, Report};
use crate::sip::{VoiceCall, VoiceState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Commands made of voice telemetry start with this.
pub const PREFIX: &str = "Voice Telemetry: ";

/// What a voice telemetry call does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// Tell whether branding before 0+ InterLATA calls (option switch 170) is on.
    Hear,
    /// Make option switch 170 on (true) or off (false).
    Set(bool),
    /// Have the phone play its branding message (register 968).
    Play,
    /// Have the phone forget its branding message (register 971).
    Erase,
}

/// A voice telemetry call the program can make.
pub struct Action {
    pub name: &'static str,
    pub what: &'static str,
    pub kind: Kind,
}

pub const ACTIONS: &[Action] = &[
    Action {
        name: "Hear Branding Setting",
        what: "Keys register 104 (remote voice telemetry, which is on for this call to work) and \
               register 170 (option switch 170: the branding message before 0+ InterLATA calls), and \
               compares the phone's two answers to tell whether 170 is on. Changes nothing.",
        kind: Kind::Hear,
    },
    Action {
        name: "Turn Branding On",
        what: "Turns option switch 170 on, so the phone plays its branding message before 0+ \
               calls to InterLATA numbers (in-state long distance, the rate file's third \
               category). 0+ local calls need switch 168, 0+ IntraLATA (local toll) calls 169, \
               and 0+ interstate, international and 800 calls 171; coin calls never play it. The \
               phone only flips the switch (key 170 then **), so the program flips it, compares \
               the phone's answers with its answer for register 104 (on), and flips it back if it \
               was on already.",
        kind: Kind::Set(true),
    },
    Action {
        name: "Turn Branding Off",
        what: "Turns option switch 170 off: no branding message before 0+ InterLATA calls. Done the same \
               way as Turn Branding On.",
        kind: Kind::Set(false),
    },
    Action {
        name: "Play Branding Message",
        what: "Keys register 968: the phone plays its branding message down the line, and the \
               recording keeps it. Changes nothing.",
        kind: Kind::Play,
    },
    Action {
        name: "Erase Branding Message",
        what: "Keys register 971: the phone forgets its branding message (it plays no more \
               until a new branding file is sent).",
        kind: Kind::Erase,
    },
];

pub fn action(command: &str) -> Option<&'static Action> {
    let name = command.strip_prefix(PREFIX)?;
    ACTIONS.iter().find(|a| a.name == name)
}

pub fn command(a: &Action) -> String {
    format!("{PREFIX}{}", a.name)
}

/// 20 ms of audio counts as sound above this level (16-bit samples, RMS).
const LOUD: f64 = 300.0;
const FRAME: usize = 160;
/// How much of an answer is compared: 3 s from its first sound.
const ANSWER_FRAMES: usize = 150;
/// Hear: a value word this close to register 104's is "on".
const SAME_ANSWER: f32 = 0.9;
/// How much of a value word is compared: 0.8 s.
const WORD_FRAMES: usize = 40;

/// One 20 ms frame: loudness (dB), how often the sound crosses zero (0-1), and whether it
/// counts as sound.
#[derive(Clone, Copy, Debug)]
struct Frame {
    db: f32,
    zcr: f32,
    loud: bool,
}

fn frame_of(f: &[i16]) -> Frame {
    let rms = (f.iter().map(|&v| v as f64 * v as f64).sum::<f64>() / f.len() as f64).sqrt();
    let crossings = f.windows(2).filter(|w| (w[0] >= 0) != (w[1] >= 0)).count();
    Frame {
        db: (20.0 * rms.max(10.0).log10()) as f32,
        zcr: crossings as f32 / f.len() as f32,
        loud: rms > LOUD,
    }
}

/// What has been heard, 20 ms at a time.
struct Ear {
    all: Vec<i16>,
    pending: Vec<i16>,
    frames: Vec<Frame>,
    /// Frames with sound so far, and frames of quiet since the last sound.
    loud: usize,
    quiet_run: usize,
}

impl Ear {
    fn new() -> Ear {
        Ear {
            all: Vec::new(),
            pending: Vec::new(),
            frames: Vec::new(),
            loud: 0,
            quiet_run: 0,
        }
    }
    fn take(&mut self, s: Vec<i16>) {
        self.all.extend_from_slice(&s);
        self.pending.extend(s);
        while self.pending.len() >= FRAME {
            let f = frame_of(&self.pending[..FRAME]);
            self.pending.drain(..FRAME);
            if f.loud {
                self.loud += 1;
                self.quiet_run = 0;
            } else {
                self.quiet_run += 1;
            }
            self.frames.push(f);
        }
    }
    fn secs(&self) -> f64 {
        self.all.len() as f64 / 8000.0
    }
}

/// The phone answers a register with its number, a short pause, and the value ("one zero four
/// ... on", "one seventy ... off"; prompts 2F on and 30 off on the emulated board). This picks
/// the last word before the answer's first long pause: the value. Blips under 60 ms (the echo
/// of a keypad tone) are left out. The word comes with what follows it, `WORD_FRAMES` long.
fn value_word(answer: &[Frame]) -> Vec<Frame> {
    // runs of sound, joined across pauses under 0.2 s, then cut at the first pause of 0.6 s
    let mut words: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < answer.len() {
        if !answer[i].loud {
            i += 1;
            continue;
        }
        let start = i;
        while i < answer.len() && answer[i].loud {
            i += 1;
        }
        if i - start < 3 {
            continue;
        }
        match words.last_mut() {
            Some(w) if start - w.1 < 10 => w.1 = i,
            Some(w) if start - w.1 >= 30 => break,
            _ => words.push((start, i)),
        }
    }
    let Some(&(start, _)) = words.last() else {
        return Vec::new();
    };
    let quiet = Frame {
        db: 20.0,
        zcr: 0.0,
        loud: false,
    };
    (start..start + WORD_FRAMES)
        .map(|k| answer.get(k).copied().unwrap_or(quiet))
        .collect()
}

/// How alike two of the phone's spoken answers are, from -1 to 1 (1: the same words). Both
/// start at their first sound; a shift of up to 0.2 s is allowed for.
fn likeness(a: &[Frame], b: &[Frame]) -> f32 {
    let n = a.len().min(b.len());
    if n < 10 {
        return 0.0;
    }
    let mut best = -1.0f32;
    for lag in -10i32..=10 {
        let pairs: Vec<(Frame, Frame)> = (0..n as i32)
            .filter_map(|i| {
                let j = i + lag;
                (j >= 0 && (j as usize) < n).then(|| (a[i as usize], b[j as usize]))
            })
            .collect();
        let corr = |f: &dyn Fn(&Frame) -> f32| {
            let m = pairs.len() as f32;
            let (ma, mb) = (
                pairs.iter().map(|p| f(&p.0)).sum::<f32>() / m,
                pairs.iter().map(|p| f(&p.1)).sum::<f32>() / m,
            );
            let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
            for p in &pairs {
                let (x, y) = (f(&p.0) - ma, f(&p.1) - mb);
                ab += x * y;
                aa += x * x;
                bb += y * y;
            }
            if aa <= 1e-9 || bb <= 1e-9 {
                0.0
            } else {
                ab / (aa * bb).sqrt()
            }
        };
        let c = 0.5 * corr(&|f: &Frame| f.db) + 0.5 * corr(&|f: &Frame| f.zcr);
        best = best.max(c);
    }
    best
}

/// How a voice telemetry call went.
pub struct Outcome {
    pub result: String,
    pub answered: bool,
    pub busy: bool,
    /// The phone spoke after the bypass code.
    pub spoke: bool,
    pub recording: Vec<i16>,
}

/// The call while it runs: the SIP call, what was heard, and how it's going.
struct Line<'a> {
    call: VoiceCall,
    ear: Ear,
    out: Outcome,
    cancel: &'a AtomicBool,
    log: &'a mut dyn FnMut(String),
}

/// The call ended (or was cancelled) before it was done.
struct Ended;

impl Line<'_> {
    /// One turn: SIP, audio, notes.
    fn turn(&mut self) -> Result<(), Ended> {
        if self.cancel.load(Ordering::Relaxed) {
            self.out.result = "Cancelled".into();
            return Err(Ended);
        }
        let state = self.call.poll();
        for n in self.call.take_notes() {
            (self.log)(format!("SIP: {n}"));
        }
        let r = match state {
            Ok(VoiceState::Answered) => {
                if !self.out.answered {
                    self.out.answered = true;
                    (self.log)("The phone answered; waiting for its modem to give up".into());
                    (self.log)(format!(
                        "Keypad tones go {}",
                        if self.call.tones_as_events() {
                            "as tone events"
                        } else {
                            "in the audio"
                        }
                    ));
                }
                let heard = self.call.take_heard();
                self.ear.take(heard);
                Ok(())
            }
            Ok(VoiceState::Calling) => Ok(()),
            Err(why) => {
                self.out.busy = why == "BUSY";
                self.out.result = if self.out.answered {
                    format!("The call ended early ({why})")
                } else if self.out.busy {
                    "Busy".into()
                } else {
                    format!("No answer ({why})")
                };
                Err(Ended)
            }
        };
        std::thread::sleep(Duration::from_millis(5));
        r
    }

    /// Key, then listen: until the phone has spoken and stopped (or `max` seconds; the whole
    /// time with `whole`). Returns the answer's value word (`value_word`).
    fn ask(&mut self, keys: &str, max: f64, whole: bool) -> Result<Vec<Frame>, Ended> {
        (self.log)(format!("{:.0} s: keying {keys}", self.ear.secs()));
        self.call.key(keys);
        while self.call.keying() {
            self.turn()?;
        }
        let start = self.ear.secs();
        let first = self.ear.frames.len();
        let loud_before = self.ear.loud;
        loop {
            let t = self.ear.secs() - start;
            let onset = self.ear.frames[first..].iter().position(|f| f.loud).map(|i| first + i);
            let spoke = self.ear.loud - loud_before >= 15;
            let enough = onset.is_some_and(|o| self.ear.frames.len() >= o + ANSWER_FRAMES);
            if t >= max || (!whole && spoke && enough && self.ear.quiet_run >= 50) {
                let heard = (self.ear.loud - loud_before) as f64 * 0.02;
                (self.log)(format!("The phone answered with {heard:.1} s of sound"));
                return Ok(match onset {
                    Some(o) => value_word(&self.ear.frames[o..(o + ANSWER_FRAMES).min(self.ear.frames.len())]),
                    None => Vec::new(),
                });
            }
            self.turn()?;
        }
    }

    /// Dial to the end of the bypass code. False if the phone said nothing after it.
    fn log_on(&mut self, bypass: &str) -> Result<bool, Ended> {
        while !self.out.answered {
            self.turn()?;
        }
        // the phone's modem sends its answer tone and carrier, then gives up and goes quiet
        let answered_at = self.ear.secs();
        loop {
            let since = self.ear.secs() - answered_at;
            let tone_then_quiet = self.ear.loud >= 100 && self.ear.quiet_run >= 125;
            let no_tone = since >= 15.0 && self.ear.loud < 25 && self.ear.quiet_run >= 125;
            if tone_then_quiet || no_tone || since >= 60.0 {
                break;
            }
            self.turn()?;
        }
        (self.log)(format!(
            "{:.0} s: the phone's modem went quiet; keying the bypass code",
            self.ear.secs()
        ));
        let mut code = String::from("#");
        code.extend(bypass.chars().filter(|c| c.is_ascii_digit()));
        self.call.key(&code);
        while self.call.keying() {
            self.turn()?;
        }
        let start = self.ear.secs();
        let loud_before = self.ear.loud;
        loop {
            let t = self.ear.secs() - start;
            let spoke = self.ear.loud - loud_before >= 15;
            if t >= 10.0 || (spoke && t >= 1.5 && self.ear.quiet_run >= 50) {
                break;
            }
            self.turn()?;
        }
        let heard = (self.ear.loud - loud_before) as f64 * 0.02;
        self.out.spoke = heard >= 0.3;
        (self.log)(if self.out.spoke {
            format!("The phone spoke ({heard:.1} s of sound): it took the bypass code")
        } else {
            "The phone said nothing after the bypass code. Check the bypass code (register 400) \
             and that remote voice telemetry (option 104) is on"
                .into()
        });
        Ok(self.out.spoke)
    }

    /// The call itself, once dialed; the result goes in `out.result`.
    fn talk(&mut self, bypass: &str, action: &Action) -> Result<(), Ended> {
        if !self.log_on(bypass)? {
            self.out.result = format!("{}: the phone didn't speak after the bypass code", action.name);
            return Ok(());
        }
        let on_word = |s: bool| if s { "on" } else { "off" };
        self.out.result = match action.kind {
            Kind::Play => {
                self.ask("968", 15.0, true)?;
                "The phone played its branding message: listen to the recording".into()
            }
            Kind::Erase => {
                self.ask("971", 10.0, false)?;
                "The phone was told to erase its branding message (register 971)".into()
            }
            Kind::Hear => {
                let on = self.ask("104", 10.0, false)?;
                let now = self.ask("170", 10.0, false)?;
                let s = likeness(&on, &now);
                (self.log)(format!(
                    "Its value word for 170 is {s:.2} alike its value word for 104 (on)"
                ));
                if on.is_empty() || now.is_empty() {
                    "The phone didn't answer for 104 or 170: listen to the recording".into()
                } else {
                    format!(
                        "Branding before 0+ InterLATA calls (option 170) is probably {} (its answer {} the \
                         answer for option 104, which is on; likeness {s:.2})",
                        on_word(s >= SAME_ANSWER),
                        if s >= SAME_ANSWER { "matches" } else { "differs from" }
                    )
                }
            }
            Kind::Set(want) => {
                let on = self.ask("104", 10.0, false)?;
                let before = self.ask("170", 10.0, false)?;
                self.ask("**", 10.0, false)?;
                let after = self.ask("170", 10.0, false)?;
                let (sb, sa) = (likeness(&on, &before), likeness(&on, &after));
                (self.log)(format!(
                    "Likeness with the answer for 104 (on): {sb:.2} before the flip, {sa:.2} after"
                ));
                if on.is_empty() || before.is_empty() || after.is_empty() || (sa - sb).abs() < 0.05 {
                    // can't tell which is on: put it back as it was
                    self.ask("**", 10.0, false)?;
                    self.ask("170", 10.0, false)?;
                    "Couldn't tell the phone's on from its off, so option 170 was flipped back as \
                     it was: listen to the recording"
                        .into()
                } else if (sa > sb) == want {
                    format!(
                        "Branding before 0+ InterLATA calls (option 170) was {} and is now {}",
                        on_word(!want),
                        on_word(want)
                    )
                } else {
                    // it was already as wanted: flip it back
                    self.ask("**", 10.0, false)?;
                    let back = self.ask("170", 10.0, false)?;
                    (self.log)(format!("Flipped back; likeness now {:.2}", likeness(&on, &back)));
                    format!(
                        "Branding before 0+ InterLATA calls (option 170) was already {}; it was flipped and \
                         flipped back, so it is {} now",
                        on_word(want),
                        on_word(want)
                    )
                }
            }
        };
        Ok(())
    }
}

/// Make the call: dial, wait for the phone's modem to give up, key the bypass code and the
/// action's registers, listen, hang up. `log` gets the progress.
pub fn run(
    sip: &crate::sip::SipConfig,
    number: &str,
    bypass: &str,
    action: &Action,
    timeout: Duration,
    cancel: &AtomicBool,
    log: &mut dyn FnMut(String),
) -> Outcome {
    let out = Outcome {
        result: String::new(),
        answered: false,
        busy: false,
        spoke: false,
        recording: Vec::new(),
    };
    let call = match VoiceCall::dial(sip, number, timeout) {
        Ok(c) => c,
        Err(e) => {
            return Outcome {
                result: format!("Couldn't call: {e}"),
                ..out
            }
        }
    };
    let mut line = Line {
        call,
        ear: Ear::new(),
        out,
        cancel,
        log,
    };
    let finished = line.talk(bypass, action).is_ok();
    let Line {
        call,
        ear,
        mut out,
        log,
        ..
    } = line;
    // a call that ended by itself needs no hang-up; a finished or cancelled one does
    if finished || out.result == "Cancelled" {
        for n in call.hang_up() {
            log(format!("SIP: {n}"));
        }
    }
    out.recording = ear.all;
    out
}

/// Where a recording goes: the call log folder, named by time and phone.
fn save_recording(ani: &str, samples: &[i16]) -> Result<std::path::PathBuf, String> {
    let dir = crate::model::Db::call_log_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let digits: String = ani.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let name = format!(
        "{} {digits} voice telemetry.wav",
        chrono::Local::now().format("%Y-%m-%d %H%M%S")
    );
    let path = dir.join(name);
    let f: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
    std::fs::write(&path, crate::voice::write_wav(&f, 8000)).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Why a phone can't have a voice telemetry call now, if it can't.
pub fn refusal(setup: &CallSetup, bypass: &str) -> Option<String> {
    if setup.connection != Connection::Sip {
        return Some(
            "Voice telemetry calls need the built-in SIP modem (Modem Settings > Connection), \
             which can key tones and record what the phone says"
                .into(),
        );
    }
    if let Err(e) = &setup.sip {
        return Some(e.clone());
    }
    if !bypass.chars().any(|c| c.is_ascii_digit()) {
        return Some("This phone has no bypass code (register 400) in its details".into());
    }
    None
}

/// Run a voice telemetry call on a background thread, reporting like a modem call.
pub fn spawn(
    setup: CallSetup,
    bypass: String,
    action: &'static Action,
    tx: Sender<LinkEvent>,
    cancel: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let mut rep = Report::default();
        if let Some(why) = refusal(&setup, &bypass) {
            rep.result = why;
            let _ = tx.send(LinkEvent::Done(Box::new(rep)));
            return;
        }
        let sip = setup.sip.clone().unwrap_or_default();
        let _ = tx.send(LinkEvent::Status(format!("Voice telemetry call to {}", setup.ani)));
        // the phone answers after some rings (register 408), then its modem tries for about 30 s
        let timeout = Duration::from_secs(setup.connect_timeout.clamp(90, 120) as u64);
        let t0 = Instant::now();
        let out = run(&sip, &setup.target, &bypass, action, timeout, &cancel, &mut |l| {
            let _ = tx.send(LinkEvent::Log(l));
        });
        rep.connected = out.answered;
        rep.logged_on = out.spoke;
        rep.busy = out.busy;
        rep.result = out.result;
        if out.recording.len() > 8000 {
            match save_recording(&setup.ani, &out.recording) {
                Ok(p) => {
                    let _ = tx.send(LinkEvent::Log(format!(
                        "Recording ({:.0} s) saved: {}",
                        out.recording.len() as f64 / 8000.0,
                        p.display()
                    )));
                    rep.result = format!("{} - recording saved in the call logs", rep.result);
                }
                Err(e) => {
                    let _ = tx.send(LinkEvent::Log(format!("Couldn't save the recording: {e}")));
                }
            }
        }
        let _ = tx.send(LinkEvent::Log(format!(
            "Voice telemetry call took {} s",
            t0.elapsed().as_secs()
        )));
        let _ = tx.send(LinkEvent::Done(Box::new(rep)));
    });
}

/// The action a command-line word names.
fn cli_action(word: &str) -> Option<&'static Action> {
    let i = match word.to_ascii_lowercase().as_str() {
        "hear" => 0,
        "on" => 1,
        "off" => 2,
        "play" => 3,
        "erase" => 4,
        _ => {
            eprintln!("unknown action {word} (hear, on, off, play or erase)");
            return None;
        }
    };
    Some(&ACTIONS[i])
}

/// Make the call from the command line, print its progress, and save the recording.
fn cli_run(sip: &crate::sip::SipConfig, number: &str, bypass: &str, action: &Action, wav: Option<&String>) -> i32 {
    let cancel = AtomicBool::new(false);
    let out = run(
        sip,
        number,
        bypass,
        action,
        Duration::from_secs(90),
        &cancel,
        &mut |l| println!("{l}"),
    );
    println!("Result: {}", out.result);
    if let Some(path) = wav {
        let f: Vec<f32> = out.recording.iter().map(|&s| s as f32 / 32768.0).collect();
        if let Err(e) = std::fs::write(path, crate::voice::write_wav(&f, 8000)) {
            eprintln!("couldn't write {path}: {e}");
        } else {
            println!(
                "recording ({:.0} s) written to {path}",
                out.recording.len() as f64 / 8000.0
            );
        }
    }
    if out.spoke {
        0
    } else {
        1
    }
}

/// `--telemetry <number> <bypass> <hear|on|off|play|erase> [recording.wav]`: one voice telemetry
/// call with the built-in SIP modem. The account comes from Modem Settings, or from
/// `SIP_ACCOUNT=<server[:port]>,<user>,<password>` (for a test server).
pub fn cli_telemetry(args: &[String]) -> i32 {
    if args.len() < 3 {
        eprintln!("usage: --telemetry <number> <bypass code> <hear|on|off|play|erase> [recording.wav]");
        return 2;
    }
    let Some(action) = cli_action(&args[2]) else {
        return 2;
    };
    let sip = match std::env::var("SIP_ACCOUNT") {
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
        Err(_) => crate::calls::sip_account(&crate::model::Db::load_or_sample().settings),
    };
    let sip = match sip {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    cli_run(&sip, &args[0], &args[1], action, args.get(3))
}

/// `--telemetry-phone <saved phone's number> <hear|on|off|play|erase> [recording.wav]`: the same
/// call to a phone saved in the program, with its dial string and bypass code (never printed)
/// and the SIP account from Modem Settings.
pub fn cli_telemetry_phone(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("usage: --telemetry-phone <saved phone's number> <hear|on|off|play|erase> [recording.wav]");
        return 2;
    }
    let Some(action) = cli_action(&args[1]) else {
        return 2;
    };
    let digits = |s: &str| s.chars().filter(|c| c.is_ascii_digit()).collect::<String>();
    let db = crate::model::Db::load_or_sample();
    let Some(p) = db.phones.iter().find(|p| digits(&p.ani) == digits(&args[0])) else {
        eprintln!("no phone {} is saved in the program", args[0]);
        return 2;
    };
    let setup = db.call_setup(p);
    if let Some(why) = refusal(&setup, &p.bypass) {
        eprintln!("{why}");
        return 2;
    }
    let sip = setup.sip.clone().unwrap_or_default();
    println!("{}: {} (dialing {})", p.ani, action.name, setup.target);
    cli_run(&sip, &setup.target, &p.bypass, action, args.get(2))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keypad_tones_are_the_right_pairs() {
        // the strongest frequencies of a tone are its row and column
        let power = |s: &[i16], f: f64| {
            let (mut re, mut im) = (0.0, 0.0);
            for (i, &v) in s.iter().enumerate() {
                let a = std::f64::consts::TAU * f * i as f64 / 8000.0;
                re += v as f64 * a.cos();
                im += v as f64 * a.sin();
            }
            re * re + im * im
        };
        let freqs = [697.0, 770.0, 852.0, 941.0, 1209.0, 1336.0, 1477.0, 1633.0];
        for (k, row, col) in [
            ('1', 697.0, 1209.0),
            ('0', 941.0, 1336.0),
            ('#', 941.0, 1477.0),
            ('*', 941.0, 1209.0),
        ] {
            let s = crate::sip::dtmf(k, 120);
            let mut by: Vec<(f64, f64)> = freqs.iter().map(|&f| (power(&s, f), f)).collect();
            by.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
            let mut top = [by[0].1, by[1].1];
            top.sort_by(|a, b| a.partial_cmp(b).unwrap());
            assert_eq!(top, [row, col], "key {k}");
            assert!(s.iter().all(|v| v.unsigned_abs() < 16000));
        }
    }

    #[test]
    fn actions_are_found_by_their_command() {
        for a in ACTIONS {
            assert_eq!(action(&command(a)).map(|x| x.name), Some(a.name));
        }
        assert!(action("Get Alarms").is_none());
    }

    #[test]
    fn the_same_words_are_alike_and_other_words_are_not() {
        // stand-in "words": a vowel-like hum, then a hiss, in different orders and lengths
        let hum = |ms: usize| crate::sip::dtmf('1', ms);
        let hiss = |ms: usize| -> Vec<i16> {
            (0..8 * ms)
                .map(|i| ((i as u32).wrapping_mul(2654435761) >> 19) as i16 - 4096)
                .collect()
        };
        let quiet = |ms: usize| vec![0i16; 8 * ms];
        let frames = |parts: Vec<Vec<i16>>| -> Vec<Frame> {
            let s: Vec<i16> = parts.concat();
            let all: Vec<Frame> = s.chunks(FRAME).filter(|c| c.len() == FRAME).map(frame_of).collect();
            let o = all.iter().position(|f| f.loud).unwrap();
            all[o..(o + ANSWER_FRAMES).min(all.len())].to_vec()
        };
        let on = || vec![quiet(300), hum(400), quiet(200), hum(300), quiet(2600)];
        let off = || vec![quiet(500), hum(300), hiss(400), quiet(2600)];
        let a = frames(on());
        let b = frames(on());
        let c = frames(off());
        // the same answer arriving a little later still matches
        let mut late = vec![quiet(60)];
        late.extend(on());
        let d = frames(late);
        assert!(likeness(&a, &b) > 0.99);
        assert!(likeness(&a, &d) > 0.95);
        assert!(likeness(&a, &c) < SAME_ANSWER, "{}", likeness(&a, &c));
    }

    #[test]
    fn the_value_is_the_last_word_before_the_long_pause() {
        let f = |loud: bool, db: f32| Frame { db, zcr: 0.1, loud };
        let mut a = Vec::new();
        a.extend(std::iter::repeat_n(f(true, 70.0), 2)); // a keypad tone's echo
        a.extend(std::iter::repeat_n(f(false, 20.0), 20));
        a.extend(std::iter::repeat_n(f(true, 75.0), 30)); // "one"
        a.extend(std::iter::repeat_n(f(false, 20.0), 3));
        a.extend(std::iter::repeat_n(f(true, 74.0), 20)); // "seventy"
        a.extend(std::iter::repeat_n(f(false, 20.0), 16)); // the pause before the value
        a.extend(std::iter::repeat_n(f(true, 80.0), 18)); // "off"
        a.extend(std::iter::repeat_n(f(false, 20.0), 40)); // the long pause
        a.extend(std::iter::repeat_n(f(true, 75.0), 30)); // the answer again
        let w = value_word(&a);
        assert_eq!(w.len(), WORD_FRAMES);
        assert_eq!(w.iter().filter(|x| x.loud).count(), 18);
        assert_eq!(w[0].db, 80.0);
        assert!(value_word(&[]).is_empty());
    }

    #[test]
    fn the_ear_tells_sound_from_quiet() {
        let mut e = Ear::new();
        e.take(vec![0; 8000]);
        assert_eq!((e.loud, e.quiet_run), (0, 50));
        e.take(crate::sip::dtmf('5', 500));
        assert_eq!((e.loud, e.quiet_run), (25, 0));
        e.take(vec![20; 1600]);
        assert_eq!(e.quiet_run, 10);
    }
}
