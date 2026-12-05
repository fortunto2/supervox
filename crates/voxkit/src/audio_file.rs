//! Compressed recordings: a streaming Opus-in-Ogg encoder and decode-on-demand.
//!
//! Both shell out to `ffmpeg` (already required for network sources). Raw 16-bit WAV
//! costs 115-350 MB an hour; mono speech Opus at 24 kbps is ~11 MB an hour and is
//! playable while it is still being written, so a crash loses nothing.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

use crate::types::AudioChunk;

/// Extension of a saved recording.
pub const RECORDING_EXT: &str = "opus";
/// Bitrate of a saved recording, bits/s (voice, mono).
pub const BITRATE: u32 = 24_000;
/// Sample rate recordings are stored (and decoded) at.
pub const STORE_RATE: u32 = 16_000;

/// `ffmpeg`, preferring PATH, then the Homebrew locations (a GUI-launched or tmux shell may lack them).
pub fn ffmpeg_bin() -> PathBuf {
    which_on_path()
        .or_else(|| {
            ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"]
                .iter()
                .map(PathBuf::from)
                .find(|p| p.is_file())
        })
        .unwrap_or_else(|| "ffmpeg".into())
}

fn which_on_path() -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("ffmpeg"))
            .find(|p| p.is_file())
    })
}

/// True when ffmpeg is present and has an Opus encoder.
pub fn opus_available() -> bool {
    Command::new(ffmpeg_bin())
        .args(["-hide_banner", "-encoders"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("libopus"))
        .unwrap_or(false)
}

/// Streams PCM into `ffmpeg -c:a libopus`; the file grows as audio arrives.
pub struct OpusWriter {
    child: Child,
    stdin: Option<ChildStdin>,
    pub path: PathBuf,
}

impl OpusWriter {
    /// Start encoding mono f32 audio arriving at `in_rate` into `path` (Ogg Opus).
    pub fn create(path: &Path, in_rate: u32) -> std::io::Result<Self> {
        let mut child = Command::new(ffmpeg_bin())
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args([
                "-f",
                "s16le",
                "-ar",
                &in_rate.to_string(),
                "-ac",
                "1",
                "-i",
                "-",
            ])
            .args(["-ar", &STORE_RATE.to_string(), "-c:a", "libopus"])
            .args([
                "-b:a",
                &BITRATE.to_string(),
                "-application",
                "voip",
                "-flush_packets",
                "1",
                "-f",
                "ogg",
            ])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take();
        Ok(Self {
            child,
            stdin,
            path: path.to_path_buf(),
        })
    }

    /// Append samples. An error means the encoder died; the caller stops recording audio.
    pub fn write(&mut self, samples: &[f32]) -> std::io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| std::io::Error::other("encoder closed"))?;
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            bytes.extend_from_slice(&((s * 32767.0).clamp(-32768.0, 32767.0) as i16).to_le_bytes());
        }
        stdin.write_all(&bytes)
    }

    /// Close the stream and wait for ffmpeg to finish the file.
    pub fn finish(mut self) -> std::io::Result<PathBuf> {
        drop(self.stdin.take());
        let status = self.child.wait()?;
        if status.success() {
            Ok(self.path)
        } else {
            Err(std::io::Error::other(format!(
                "ffmpeg exited with {status}"
            )))
        }
    }
}

/// Decode any audio file ffmpeg reads into mono f32 at [`STORE_RATE`].
pub fn decode_to_chunk(path: &Path) -> Result<AudioChunk, String> {
    let mut child = Command::new(ffmpeg_bin())
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-vn",
            "-ac",
            "1",
            "-ar",
            &STORE_RATE.to_string(),
            "-f",
            "f32le",
            "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    let mut raw = Vec::new();
    child
        .stdout
        .take()
        .ok_or("ffmpeg: no stdout")?
        .read_to_end(&mut raw)
        .map_err(|e| format!("ffmpeg read: {e}"))?;
    let status = child.wait().map_err(|e| format!("ffmpeg: {e}"))?;
    if !status.success() {
        return Err(format!("ffmpeg could not decode {}", path.display()));
    }
    let samples: Vec<f32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    Ok(AudioChunk::new(samples, STORE_RATE))
}

/// Decode `path` into a 16 kHz mono WAV at `out` (for tools that only read WAV).
pub fn decode_to_wav(path: &Path, out: &Path) -> Result<(), String> {
    let status = Command::new(ffmpeg_bin())
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar", &STORE_RATE.to_string()])
        .arg(out)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("ffmpeg could not decode {}", path.display()))
    }
}

/// True for a file that is not a WAV: judged by its first bytes (`RIFF`), so a WAV with
/// no or a wrong extension still counts as WAV.
pub fn is_compressed(path: &Path) -> bool {
    let mut head = [0u8; 4];
    match std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)) {
        Ok(()) => &head != b"RIFF",
        Err(_) => path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| !e.eq_ignore_ascii_case("wav")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(n: usize, rate: u32) -> Vec<f32> {
        (0..n)
            .map(|i| 0.4 * (2.0 * std::f32::consts::PI * 300.0 * i as f32 / rate as f32).sin())
            .collect()
    }

    #[test]
    fn opus_roundtrip_keeps_duration_and_shrinks() {
        if !opus_available() {
            eprintln!("skipped: no ffmpeg with libopus");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.opus");
        let rate = 48_000;
        let secs = 20;
        let mut w = OpusWriter::create(&path, rate).unwrap();
        let audio = tone(rate as usize * secs, rate);
        for c in audio.chunks(4800) {
            w.write(c).unwrap();
        }
        w.finish().unwrap();
        let bytes = std::fs::metadata(&path).unwrap().len();
        let wav_bytes = (rate as u64) * 2 * secs as u64;
        assert!(bytes * 10 < wav_bytes, "{bytes} vs wav {wav_bytes}");
        let back = decode_to_chunk(&path).unwrap();
        let got = back.samples.len() as f32 / STORE_RATE as f32;
        assert!((got - secs as f32).abs() < 0.2, "duration {got}");
        assert!(back.rms() > 0.1, "signal survived");
    }

    #[test]
    fn dead_encoder_reports_an_error() {
        let w = OpusWriter::create(Path::new("/nonexistent-dir/x.opus"), 16_000);
        // ffmpeg spawns, then exits at once: finish() must not claim success
        if let Ok(w) = w {
            assert!(w.finish().is_err());
        }
    }

    #[test]
    fn compressed_means_not_wav() {
        let d = tempfile::tempdir().unwrap();
        let wav = d.path().join("noext");
        std::fs::write(&wav, b"RIFF....WAVE").unwrap();
        let ogg = d.path().join("a.opus");
        std::fs::write(&ogg, b"OggS....").unwrap();
        assert!(!is_compressed(&wav));
        assert!(is_compressed(&ogg));
        assert!(!is_compressed(Path::new("missing.WAV")));
        assert!(is_compressed(Path::new("missing.opus")));
    }
}
