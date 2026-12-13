//! Series 5 voice: the 27C010 chip (128 KB) the phone speaks from, and voice branding, the
//! owner's message the phone keeps in its battery RAM.
//!
//! No download can write the chip (see `link::memory_file_info`), so the app reads chip images:
//! it lists the prompts and saves them as WAV files to listen to. Prompts 78h and up are
//! different: the firmware plays them from the battery RAM, and a PNM voice file fills them in
//! (see `branding_file`). The chip's layout is the one the firmware's prompt routine reads (and
//! the Elcotel emulator and ELCOMPILER read):
//!
//! - two 64 KB pages, picked through port A3 bit 0. Page 1 is what the phone says normally, page
//!   2 what it says with its second-language option (CA4B) on;
//! - each page starts with an index of 4-byte entries: the prompt's start in the page and its
//!   length in bytes, both little-endian. There are `first start / 4` entries (at most 128); an
//!   entry (0, 0) ends the list and a length under 2 is an empty slot;
//! - the sound is one-bit CVSD, least significant bit first, 19,200 bits a second.
//!
//! A smaller dump (a power of two) repeats to fill 128 KB, as it would on the board.

pub const RATE: u32 = 19_200;
pub const PAGE: usize = 0x10000;
pub const ROM_SIZE: usize = 2 * PAGE;
pub const MAX_ENTRIES: usize = 128;

/// One prompt: page (0 or 1), its number, and where its sound is in the page.
#[derive(Clone, Debug, PartialEq)]
pub struct Prompt {
    pub page: usize,
    pub number: usize,
    pub start: usize,
    pub len: usize,
}

impl Prompt {
    pub fn seconds(&self) -> f64 {
        self.len as f64 * 8.0 / RATE as f64
    }
}

pub struct VoiceRom {
    bytes: Vec<u8>,
    pub prompts: Vec<Prompt>,
    /// Index entries that point outside the page or into the index: (page, number).
    pub bad: Vec<(usize, usize)>,
}

impl VoiceRom {
    pub fn load(file: &[u8]) -> Result<VoiceRom, String> {
        let n = file.len();
        if !(0x2000..=ROM_SIZE).contains(&n) || !n.is_power_of_two() {
            return Err(format!(
                "{n} bytes: a voice ROM image is 128 KB (131072 bytes), or a smaller power of two from a smaller chip"
            ));
        }
        let bytes: Vec<u8> = (0..ROM_SIZE).map(|i| file[i % n]).collect();
        let mut prompts = Vec::new();
        let mut bad = Vec::new();
        for page in 0..2 {
            let p = &bytes[page * PAGE..(page + 1) * PAGE];
            if p.iter().all(|&b| b == 0xFF) {
                continue; // an empty (erased) page
            }
            let word = |i: usize| u16::from_le_bytes([p[i], p[i + 1]]) as usize;
            let count = (word(0) / 4).min(MAX_ENTRIES);
            for number in 0..count {
                let (start, len) = (word(number * 4), word(number * 4 + 2));
                if start == 0 && len == 0 {
                    break;
                }
                if len < 2 {
                    continue;
                }
                if start < count * 4 || start + len > PAGE {
                    bad.push((page, number));
                    continue;
                }
                prompts.push(Prompt {
                    page,
                    number,
                    start,
                    len,
                });
            }
        }
        if prompts.is_empty() {
            return Err(
                "no prompts found: this doesn't look like a voice ROM (its index is empty or unreadable)".into(),
            );
        }
        Ok(VoiceRom { bytes, prompts, bad })
    }

    /// The prompts on one page (0 or 1).
    pub fn page(&self, page: usize) -> impl Iterator<Item = &Prompt> {
        self.prompts.iter().filter(move |p| p.page == page)
    }

    pub fn sound(&self, p: &Prompt) -> &[u8] {
        let at = p.page * PAGE + p.start;
        &self.bytes[at..at + p.len]
    }

    /// A prompt as a WAV file (16-bit mono, 19,200 samples a second).
    pub fn wav(&self, p: &Prompt) -> Vec<u8> {
        write_wav(&decode(self.sound(p)), RATE)
    }

    /// A line per page: how many prompts and how long they play.
    pub fn summary(&self) -> String {
        (0..2)
            .map(|page| {
                let n = self.page(page).count();
                let secs: f64 = self.page(page).map(|p| p.seconds()).sum();
                format!(
                    "page {} ({}): {n} prompts, {secs:.0} s",
                    page + 1,
                    if page == 0 {
                        "what the phone says"
                    } else {
                        "the second language"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Save every prompt as `page1-031.wav` and so on in `dir` (made if missing). Returns how
    /// many were written.
    pub fn save_wavs(&self, dir: &std::path::Path) -> std::io::Result<usize> {
        std::fs::create_dir_all(dir)?;
        for p in &self.prompts {
            std::fs::write(dir.join(wav_name(p)), self.wav(p))?;
        }
        Ok(self.prompts.len())
    }
}

pub fn wav_name(p: &Prompt) -> String {
    format!("page{}-{:03}.wav", p.page + 1, p.number)
}

/// Where `save_wavs` puts a chip image's prompts: a folder beside it.
pub fn wav_folder(image: &std::path::Path) -> std::path::PathBuf {
    let stem = image
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "voice".into());
    image.with_file_name(format!("{stem} prompts"))
}

/// The decoder's integrator and step size (an MC34115-style CVSD), as the Elcotel emulator and
/// ELCOMPILER model the phone's codec.
struct Slope {
    integ: f32,
    step: f32,
    hist: u8,
}

impl Slope {
    fn push(&mut self, b: bool) -> f32 {
        self.hist = ((self.hist << 1) | b as u8) & 7;
        if self.hist == 0 || self.hist == 7 {
            self.step = (self.step + 0.018).min(0.22);
        } else {
            self.step = (self.step * 0.985).max(0.006);
        }
        self.integ = (self.integ * 0.990 + if b { self.step } else { -self.step }).clamp(-1.5, 1.5);
        self.integ
    }
}

/// CVSD bytes (least significant bit first) to samples at 19,200 a second, -1..1: the
/// integrator, two low-pass stages and a DC block.
pub fn decode(data: &[u8]) -> Vec<f32> {
    let mut s = Slope {
        integ: 0.0,
        step: 0.006,
        hist: 0,
    };
    let (mut lp1, mut lp2, mut hp_in, mut hp_out) = (0f32, 0f32, 0f32, 0f32);
    let mut out = Vec::with_capacity(data.len() * 8);
    for &byte in data {
        for bit in 0..8 {
            let integ = s.push(byte >> bit & 1 != 0);
            lp1 += 0.55 * (integ - lp1);
            lp2 += 0.55 * (lp1 - lp2);
            let o = lp2 - hp_in + 0.995 * hp_out;
            hp_in = lp2;
            hp_out = o;
            out.push((o * 0.9).clamp(-1.0, 1.0));
        }
    }
    out
}

/// Samples at 19,200 a second (-1..1) to CVSD bytes, least significant bit first: each bit says
/// whether the sound is above the decoder's integrator, so `decode` plays it back.
pub fn encode(samples: &[f32]) -> Vec<u8> {
    let mut s = Slope {
        integ: 0.0,
        step: 0.006,
        hist: 0,
    };
    let mut out = Vec::with_capacity(samples.len().div_ceil(8));
    for chunk in samples.chunks(8) {
        let mut byte = 0u8;
        for (bit, &x) in chunk.iter().enumerate() {
            let b = x > s.integ;
            s.push(b);
            byte |= (b as u8) << bit;
        }
        out.push(byte);
    }
    out
}

/// A WAV file's sound as samples (-1..1, channels mixed) and its rate. Takes 8, 16, 24 and
/// 32-bit PCM and 32-bit float.
pub fn read_wav(b: &[u8]) -> Result<(Vec<f32>, u32), String> {
    if b.len() < 12 || &b[..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a WAV recording".into());
    }
    let (mut fmt, mut data) = (None, None);
    let mut i = 12;
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let n = u32::from_le_bytes([b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) as usize;
        let body = &b[i + 8..(i + 8 + n).min(b.len())];
        match id {
            b"fmt " if body.len() >= 16 => fmt = Some(body),
            b"data" => data = Some(body),
            _ => {}
        }
        i += 8 + n + (n & 1);
    }
    let (Some(fmt), Some(data)) = (fmt, data) else {
        return Err("the WAV file has no sound in it (no fmt or data part)".into());
    };
    let word = |i: usize| u16::from_le_bytes([fmt[i], fmt[i + 1]]);
    let (format, channels, bits) = (word(0), word(2).max(1) as usize, word(14) as usize);
    let rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
    let format = if format == 0xFFFE && fmt.len() >= 26 {
        word(24)
    } else {
        format
    };
    let size = bits / 8;
    if rate == 0 || size == 0 || !matches!((format, bits), (1, 8 | 16 | 24 | 32) | (3, 32)) {
        return Err(format!(
            "this WAV's sound is stored as format {format}, {bits}-bit: save it as plain 16-bit PCM"
        ));
    }
    let frame = size * channels;
    let samples = data
        .chunks_exact(frame)
        .map(|f| {
            let sum: f32 = f
                .chunks_exact(size)
                .map(|s| match (format, bits) {
                    (3, _) => f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
                    (_, 8) => (s[0] as f32 - 128.0) / 128.0,
                    (_, 16) => i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0,
                    (_, 24) => (i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8) as f32 / 8_388_608.0,
                    _ => i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0,
                })
                .sum();
            sum / channels as f32
        })
        .collect();
    Ok((samples, rate))
}

/// Change the sample rate: averaged first when going down (so high sounds don't fold into the
/// speech band), then read between samples.
pub fn resample(x: &[f32], from: u32, to: u32) -> Vec<f32> {
    if x.is_empty() || from == to {
        return x.to_vec();
    }
    let width = (from as usize / to as usize).max(1);
    let smooth: Vec<f32> = if width > 1 {
        let mut acc = 0f32;
        let mut out = Vec::with_capacity(x.len());
        for i in 0..x.len() {
            acc += x[i];
            if i >= width {
                acc -= x[i - width];
            }
            out.push(acc / (i + 1).min(width) as f32);
        }
        out
    } else {
        x.to_vec()
    };
    let n = (x.len() as u64 * to as u64 / from as u64) as usize;
    (0..n)
        .map(|k| {
            let t = k as f64 * from as f64 / to as f64;
            let i = t as usize;
            let f = (t - i as f64) as f32;
            let a = smooth[i.min(smooth.len() - 1)];
            let b = smooth[(i + 1).min(smooth.len() - 1)];
            a + (b - a) * f
        })
        .collect()
}

// ------------------------------------------------------------------ voice branding
//
// The firmware's prompt routine (6409, the same in 05.04.04 and 05.09.00) plays prompts 78h and
// up from the battery RAM: each has a 4-byte entry (start, length) in a table at 36048 (prompt
// 78h first; 7Ah is a fixed 4 KB clip at 38D00 instead), and the sound is read from 30000 +
// start. A PNM voice file whose header has byte 2 = 0 and byte 1 >= 80h is written exactly
// there. When it arrives the phone moves the start addresses of prompts 78h and 79h from the
// file's numbering to its own (AAEA, each byte on its own, no carry), then keeps a checksum of
// each prompt's sound (B0C4, B0C6). Prompt 78h is the branding message: before a 0+ call whose
// class has its option bit on (C248 bits 4-7, option switches 168-171) the phone plays it, if
// its sound still matches the checksum (5663); coin (1+ and local) calls never play it. The
// class (EDF8, routine 85BB) is the rate category of the number's price band, from the rate
// file's band counts (limits at F39C): 1 local (168), 2 IntraLATA (169), 3 InterLATA (170),
// 5 interstate, 6 Canada and other bands and 800, 7 the fifth category (all 171). Register 968
// plays it for a test, and register 971 erases the table. Nothing in these firmwares plays 79h.

/// Where the body of a branding file goes.
pub const BRAND_AT: u32 = 0x36048;
/// The table at the start of the body: an entry for each prompt from 78h on and, at its end
/// (360C4-360C7), the checksums the phone works out itself.
pub const BRAND_TABLE: usize = 0x80;
/// Where this app puts the sound: just after the table.
pub const BRAND_SOUND_AT: u32 = BRAND_AT + BRAND_TABLE as u32;
/// From here the program loader works during a program download, which would spoil a longer
/// message (the phone then skips it: its checksum no longer matches).
pub const BRAND_SAFE_END: u32 = 0x38000;
/// The event log starts here.
pub const BRAND_END: u32 = 0x3D000;
/// The longest branding message this app makes, in bytes of sound (about 11.8 s).
pub const BRAND_MAX: usize = (BRAND_END - BRAND_SOUND_AT) as usize;

/// What the phone makes of a start address in a branding file (AAEA): prompt 78h's low byte
/// gains 48h and its high byte loses 20h; prompt 79h's low byte loses 38h and its high byte 20h.
pub fn brand_start_on_phone(prompt: u8, file_start: u16) -> u16 {
    let [lo, hi] = file_start.to_le_bytes();
    let lo = if prompt == 0x78 {
        lo.wrapping_add(0x48)
    } else {
        lo.wrapping_sub(0x38)
    };
    u16::from_le_bytes([lo, hi.wrapping_sub(0x20)])
}

/// The start address to write in a file so the phone ends up with `start` (the inverse).
pub fn brand_start_in_file(prompt: u8, start: u16) -> u16 {
    let [lo, hi] = start.to_le_bytes();
    let lo = if prompt == 0x78 {
        lo.wrapping_sub(0x48)
    } else {
        lo.wrapping_add(0x38)
    };
    u16::from_le_bytes([lo, hi.wrapping_add(0x20)])
}

/// A PNM voice file carrying `sound` (CVSD bytes) as the branding message, prompt 78h. Prompt
/// 79h points at the same sound, so the checksum the phone keeps for it is of something real.
pub fn branding_file(sound: &[u8]) -> Result<Vec<u8>, String> {
    if sound.len() < 2 {
        return Err("the message is empty".into());
    }
    if sound.len() > BRAND_MAX {
        return Err(format!(
            "the message is {:.1} s; the phone has room for {:.1} s",
            sound.len() as f64 * 8.0 / RATE as f64,
            BRAND_MAX as f64 * 8.0 / RATE as f64
        ));
    }
    let start = (BRAND_SOUND_AT - 0x30000) as u16;
    let mut body = vec![0u8; BRAND_TABLE];
    for (i, prompt) in [0x78u8, 0x79].into_iter().enumerate() {
        body[i * 4..i * 4 + 2].copy_from_slice(&brand_start_in_file(prompt, start).to_le_bytes());
        body[i * 4 + 2..i * 4 + 4].copy_from_slice(&(sound.len() as u16).to_le_bytes());
    }
    body.extend_from_slice(sound);
    let mut f = vec![0u8; crate::link::SPEED_BODY_START];
    // bytes 0-1: the address in PNM's numbering, 8000h; byte 2 = 0: a voice file
    f[1] = 0x80;
    f[4..6].copy_from_slice(&((crate::link::SPEED_BODY_START + body.len()) as u16).to_le_bytes());
    f.extend_from_slice(&crate::link::pack_body(&body));
    Ok(f)
}

/// The branding message a branding file's body sets up, as the phone will see it.
#[derive(Clone, Debug, PartialEq)]
pub struct Branding {
    /// Where the phone will read the message from (physical address).
    pub start: u32,
    pub len: usize,
    /// The message lies inside what the file itself writes.
    pub in_file: bool,
}

impl Branding {
    pub fn seconds(&self) -> f64 {
        self.len as f64 * 8.0 / RATE as f64
    }

    pub fn end(&self) -> u32 {
        self.start + self.len as u32
    }
}

/// Prompt 78h as a branding file's body (unpacked, as written at 36048) sets it up.
pub fn branding_in(body: &[u8]) -> Option<Branding> {
    if body.len() < 4 {
        return None;
    }
    let start = brand_start_on_phone(0x78, u16::from_le_bytes([body[0], body[1]]));
    let len = u16::from_le_bytes([body[2], body[3]]) as usize;
    let start = 0x30000 + start as u32;
    let in_file = start >= BRAND_AT + 4 && start + len as u32 <= BRAND_AT + body.len() as u32;
    Some(Branding { start, len, in_file })
}

/// A recording made into a branding file: the file, how it will sound (a WAV) and how long it is.
pub struct MadeBranding {
    pub file: Vec<u8>,
    pub preview: Vec<u8>,
    pub seconds: f64,
}

/// Make a branding file from a WAV recording: mixed to one channel, quiet ends trimmed, made as
/// loud as it can be without clipping, resampled to 19,200 a second and coded the way the
/// phone's codec plays it.
pub fn branding_from_wav(wav: &[u8]) -> Result<MadeBranding, String> {
    let (x, rate) = read_wav(wav)?;
    let peak = x.iter().fold(0f32, |m, v| m.max(v.abs()));
    if peak < 1e-4 {
        return Err("the recording is silent".into());
    }
    let quiet = peak * 0.02;
    let first = x.iter().position(|v| v.abs() > quiet).unwrap_or(0);
    let last = x.iter().rposition(|v| v.abs() > quiet).unwrap_or(x.len() - 1);
    // keep a short pause each side (50 ms)
    let pad = rate as usize / 20;
    let x: Vec<f32> = x[first.saturating_sub(pad)..(last + pad).min(x.len() - 1) + 1]
        .iter()
        .map(|v| v / peak * 0.9)
        .collect();
    let x = resample(&x, rate, RATE);
    let sound = encode(&x);
    let file = branding_file(&sound)?;
    Ok(MadeBranding {
        preview: write_wav(&decode(&sound), RATE),
        seconds: sound.len() as f64 * 8.0 / RATE as f64,
        file,
    })
}

/// Where `branding_from_wav`'s results go: `<name> branding.V94` and `<name> branding preview.wav`
/// beside the recording.
pub fn branding_paths(recording: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let stem = recording
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "message".into());
    (
        recording.with_file_name(format!("{stem} branding.V94")),
        recording.with_file_name(format!("{stem} branding preview.wav")),
    )
}

/// Make the branding file and its preview from a recording and save them. Returns the file's
/// path and a line saying what was made.
pub fn save_branding(recording: &std::path::Path) -> Result<(std::path::PathBuf, String), String> {
    let wav = std::fs::read(recording).map_err(|e| format!("can't read {}: {e}", recording.display()))?;
    let made = branding_from_wav(&wav)?;
    let (file, preview) = branding_paths(recording);
    std::fs::write(&file, &made.file).map_err(|e| format!("can't write {}: {e}", file.display()))?;
    std::fs::write(&preview, &made.preview).map_err(|e| format!("can't write {}: {e}", preview.display()))?;
    let mut line = format!(
        "Made {} ({:.1} s; listen to {} for how the phone will sound)",
        file.display(),
        made.seconds,
        preview.display()
    );
    if made.seconds > (BRAND_SAFE_END - BRAND_SOUND_AT) as f64 * 8.0 / RATE as f64 {
        line.push_str(&format!(
            ". Over {:.1} s, a program download spoils its end and the phone stops playing it until it is sent again",
            (BRAND_SAFE_END - BRAND_SOUND_AT) as f64 * 8.0 / RATE as f64
        ));
    }
    Ok((file, line))
}

/// `--make-branding RECORDING.wav`: make `<name> branding.V94` (and a preview WAV) beside it.
pub fn cli_make_branding(args: &[String]) -> i32 {
    let Some(path) = args.first() else {
        eprintln!("usage: payphone-manager --make-branding RECORDING.wav");
        return 2;
    };
    match save_branding(std::path::Path::new(path)) {
        Ok((_, line)) => {
            println!("{line}");
            0
        }
        Err(e) => {
            eprintln!("{path}: {e}");
            2
        }
    }
}

pub fn write_wav(samples: &[f32], rate: u32) -> Vec<u8> {
    let data = samples.len() * 2;
    let mut b = Vec::with_capacity(44 + data);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data as u32).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&1u16.to_le_bytes()); // mono
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * 2).to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&(data as u32).to_le_bytes());
    for s in samples {
        b.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes());
    }
    b
}

/// `--voice-rom FILE [save]`: list a chip image's prompts, and with `save` write them as WAV
/// files in a folder beside it.
pub fn cli_voice_rom(args: &[String]) -> i32 {
    let Some(path) = args.first() else {
        eprintln!("usage: payphone-manager --voice-rom FILE.BIN [save]");
        return 2;
    };
    let rom = match std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|b| VoiceRom::load(&b))
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{path}: {e}");
            return 2;
        }
    };
    println!("{path}: {}", rom.summary());
    for p in &rom.prompts {
        println!(
            "  page {} prompt {:3} ({:02X}): {:5} bytes, {:.2} s",
            p.page + 1,
            p.number,
            p.number,
            p.len,
            p.seconds()
        );
    }
    for (page, n) in &rom.bad {
        println!(
            "  page {} prompt {n}: its index entry points outside the page",
            page + 1
        );
    }
    if args.get(1).is_some_and(|a| a == "save") {
        let dir = wav_folder(std::path::Path::new(path));
        match rom.save_wavs(&dir) {
            Ok(n) => println!("saved {n} WAV files in {}", dir.display()),
            Err(e) => {
                eprintln!("can't save in {}: {e}", dir.display());
                return 1;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 128 KB image with these prompts on page 1, after an index of `slots` entries.
    fn image(slots: usize, prompts: &[Vec<u8>]) -> Vec<u8> {
        let mut b = vec![0xFFu8; ROM_SIZE];
        let mut at = slots * 4;
        for i in 0..slots {
            let (s, l) = match prompts.get(i) {
                Some(p) => (at, p.len()),
                None => (slots * 4, 0),
            };
            b[i * 4..i * 4 + 2].copy_from_slice(&(s as u16).to_le_bytes());
            b[i * 4 + 2..i * 4 + 4].copy_from_slice(&(l as u16).to_le_bytes());
            if let Some(p) = prompts.get(i) {
                b[at..at + p.len()].copy_from_slice(p);
                at += p.len();
            }
        }
        b
    }

    #[test]
    fn a_voice_rom_lists_its_prompts_and_plays_them() {
        let rom = VoiceRom::load(&image(4, &[vec![0x55; 2400], vec![0xAA; 4800]])).unwrap();
        assert_eq!(rom.prompts.len(), 2);
        assert_eq!((rom.prompts[1].start, rom.prompts[1].len), (16 + 2400, 4800));
        assert!((rom.prompts[0].seconds() - 1.0).abs() < 1e-9);
        assert_eq!(rom.page(1).count(), 0, "an erased second page has no prompts");
        let wav = rom.wav(&rom.prompts[0]);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(wav.len(), 44 + 2400 * 8 * 2);
        assert_eq!(wav_name(&rom.prompts[1]), "page1-001.wav");
        // a 64 KB dump repeats into both pages
        let half = image(4, &[vec![0x55; 100]])[..PAGE].to_vec();
        let rom = VoiceRom::load(&half).unwrap();
        assert_eq!((rom.page(0).count(), rom.page(1).count()), (1, 1));
    }

    #[test]
    fn branding_addresses_move_as_the_phone_moves_them() {
        // what the emulated phone did after a download: 60C8 -> 4010 for 78h, 68C8 -> 4890 for 79h
        assert_eq!(brand_start_on_phone(0x78, 0x60C8), 0x4010);
        assert_eq!(brand_start_on_phone(0x79, 0x68C8), 0x4890);
        for s in [0x60C8u16, 0x0000, 0xFFFF, 0x7FB8] {
            assert_eq!(brand_start_on_phone(0x78, brand_start_in_file(0x78, s)), s);
            assert_eq!(brand_start_on_phone(0x79, brand_start_in_file(0x79, s)), s);
        }
    }

    #[test]
    fn a_recording_becomes_a_branding_file() {
        // one second of a 440 Hz tone at 8 kHz, with quiet ends
        let mut x = vec![0f32; 800];
        x.extend((0..8000).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 8000.0).sin() * 0.5));
        x.extend(vec![0f32; 800]);
        let wav = write_wav(&x, 8000);
        let (back, rate) = read_wav(&wav).unwrap();
        assert_eq!((back.len(), rate), (x.len(), 8000));
        let made = branding_from_wav(&wav).unwrap();
        assert!((made.seconds - 1.1).abs() < 0.05, "{}", made.seconds);
        let info = crate::link::memory_file_info(&made.file).unwrap();
        assert!(info.problems.is_empty(), "{:?}", info.problems);
        assert_eq!(info.physical, BRAND_AT);
        let b = info.branding.clone().unwrap();
        assert_eq!(b.start, BRAND_SOUND_AT);
        assert!(b.in_file);
        assert_eq!(b.len, info.len - BRAND_TABLE);
        // the coded sound plays back as the tone: compare with the input, allowing for the
        // decoder's delay
        let body = crate::link::unpack_body(&made.file[crate::link::SPEED_BODY_START..]);
        let played = decode(&body[BRAND_TABLE..]);
        let want = resample(&x[400..x.len() - 400], 8000, RATE);
        let best = (0..40)
            .map(|lag| {
                let n = want.len().min(played.len() - lag);
                let (mut xy, mut xx, mut yy) = (0f64, 0f64, 0f64);
                for i in 0..n {
                    let (a, b) = (want[i] as f64, played[i + lag] as f64);
                    xy += a * b;
                    xx += a * a;
                    yy += b * b;
                }
                xy / (xx * yy).sqrt()
            })
            .fold(f64::MIN, f64::max);
        assert!(best > 0.8, "the decoded tone matches the input only {best:.2}");
        // a silent recording or one too long is refused
        assert!(branding_from_wav(&write_wav(&[0.0; 4000], 8000)).is_err());
        assert!(branding_file(&vec![0x55; BRAND_MAX + 1]).is_err());
    }

    #[test]
    fn other_files_are_not_voice_roms() {
        assert!(VoiceRom::load(&[0u8; 1000]).is_err());
        assert!(VoiceRom::load(&vec![0xFFu8; ROM_SIZE]).is_err());
        // an entry pointing into the index is reported, not played
        let mut b = image(2, &[vec![1; 10]]);
        b[4..8].copy_from_slice(&[2, 0, 10, 0]);
        let rom = VoiceRom::load(&b).unwrap();
        assert_eq!(rom.bad, vec![(0, 1)]);
    }
}
