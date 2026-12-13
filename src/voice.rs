//! Series 5 voice ROMs: the 27C010 chip (128 KB) the phone speaks from.
//!
//! No download can write this chip (see `link::memory_file_info`), so the app reads chip images
//! instead: it lists the prompts and saves them as WAV files to listen to. The layout is the one
//! the firmware's prompt routine reads (and the Elcotel emulator and ELCOMPILER read):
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
