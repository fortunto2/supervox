//! Limits on a live recording: it must not run forever, sit idle, or fill the disk.
//!
//! Pure decisions over durations and free bytes; `app.rs` feeds it the clock and the
//! volume and acts on the verdicts (graceful stop = the same path as the user's stop).

use std::time::Duration;

pub const GB: u64 = 1024 * 1024 * 1024;
/// Below this free space the audio file stops growing (transcript continues).
pub const AUDIO_OFF_BELOW: u64 = 10 * GB;
/// Below this free space the whole recording stops.
pub const STOP_BELOW: u64 = 5 * GB;
/// How long before a time limit the stream carries a warning.
pub const WARN_BEFORE: Duration = Duration::from_secs(10 * 60);
/// Idle stop gets a shorter heads-up.
pub const IDLE_WARN_BEFORE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// Hard cap on one recording; `None` = unlimited (only when asked for explicitly).
    pub max: Option<Duration>,
    /// Stop after this long without a transcript segment; `None` = off.
    pub idle: Option<Duration>,
}

impl Limits {
    /// `max_hours` / `idle_minutes` as configured: 0 means off.
    pub fn from_config(max_hours: f32, idle_minutes: u32) -> Self {
        Self {
            max: (max_hours > 0.0).then(|| Duration::from_secs_f32(max_hours * 3600.0)),
            idle: (idle_minutes > 0).then(|| Duration::from_secs(idle_minutes as u64 * 60)),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// A line for the stream (`{"type":"warning"}`) and the status bar.
    Warn(String),
    /// Stop writing audio, keep the transcript.
    AudioOff(String),
    /// Stop the recording gracefully.
    Stop(String),
}

#[derive(Debug)]
pub struct Guard {
    limits: Limits,
    warned_max: bool,
    warned_idle: bool,
    audio_off: bool,
}

impl Guard {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            warned_max: false,
            warned_idle: false,
            audio_off: false,
        }
    }

    /// `elapsed`: since the recording started; `silent`: since the last transcript segment
    /// (or the start); `free`: bytes free on the volume holding `~/.supervox`.
    pub fn check(
        &mut self,
        elapsed: Duration,
        silent: Duration,
        free: Option<u64>,
    ) -> Vec<Verdict> {
        let mut out = Vec::new();
        if let Some(free) = free {
            if free < STOP_BELOW {
                out.push(Verdict::Stop(format!(
                    "disk almost full ({:.1} GB free): recording stopped",
                    free as f64 / GB as f64
                )));
                return out;
            }
            if free < AUDIO_OFF_BELOW && !self.audio_off {
                self.audio_off = true;
                out.push(Verdict::AudioOff(format!(
                    "low disk ({:.1} GB free): audio no longer saved, transcript continues",
                    free as f64 / GB as f64
                )));
            }
        }
        if let Some(max) = self.limits.max {
            if elapsed >= max {
                out.push(Verdict::Stop(format!(
                    "time limit of {} reached: recording stopped (pass --max-hours N to allow longer)",
                    fmt_dur(max)
                )));
                return out;
            }
            if !self.warned_max && elapsed + WARN_BEFORE >= max {
                self.warned_max = true;
                out.push(Verdict::Warn(format!(
                    "recording stops in {} (limit {})",
                    fmt_dur(max - elapsed),
                    fmt_dur(max)
                )));
            }
        }
        if let Some(idle) = self.limits.idle {
            if silent >= idle {
                out.push(Verdict::Stop(format!(
                    "no speech for {}: recording stopped",
                    fmt_dur(idle)
                )));
                return out;
            }
            if !self.warned_idle && silent + IDLE_WARN_BEFORE >= idle && idle > IDLE_WARN_BEFORE {
                self.warned_idle = true;
                out.push(Verdict::Warn(format!(
                    "no speech for {}; recording stops in {} unless someone speaks",
                    fmt_dur(silent),
                    fmt_dur(idle - silent)
                )));
            }
        }
        // Speech after the idle warning re-arms it
        if self
            .limits
            .idle
            .is_some_and(|i| silent + IDLE_WARN_BEFORE < i)
        {
            self.warned_idle = false;
        }
        out
    }
}

/// A running recording's guard plus the clock it is judged against.
pub struct Watch {
    guard: Guard,
    started: std::time::Instant,
    last_speech: std::time::Instant,
    last_check: Option<std::time::Instant>,
}

/// How often the volume is looked at.
const CHECK_EVERY: Duration = Duration::from_secs(15);

impl Watch {
    pub fn start(limits: Limits) -> Self {
        let now = std::time::Instant::now();
        Self {
            guard: Guard::new(limits),
            started: now,
            last_speech: now,
            last_check: None,
        }
    }

    /// A transcript segment arrived (any speaker). Heartbeats never call this.
    pub fn speech(&mut self) {
        self.last_speech = std::time::Instant::now();
    }

    /// Called every UI tick; looks at the clock and disk at most every 15 s.
    pub fn tick(&mut self, volume: &std::path::Path) -> Vec<Verdict> {
        let now = std::time::Instant::now();
        if self.last_check.is_some_and(|t| now - t < CHECK_EVERY) {
            return Vec::new();
        }
        self.last_check = Some(now);
        self.guard.check(
            now - self.started,
            now - self.last_speech,
            free_bytes(volume),
        )
    }
}

fn fmt_dur(d: Duration) -> String {
    let m = d.as_secs().div_ceil(60);
    if m >= 60 && m.is_multiple_of(60) {
        format!("{} h", m / 60)
    } else if m >= 60 {
        format!("{} h {} min", m / 60, m % 60)
    } else {
        format!("{m} min")
    }
}

/// Free bytes on the volume holding `path`; `None` when it cannot be read.
pub fn free_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let probe = std::iter::successors(Some(path), |p| p.parent()).find(|p| p.exists())?;
    let c = std::ffi::CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` a zeroed statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: u64 = 3600;
    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }
    fn guard() -> Guard {
        Guard::new(Limits::from_config(3.0, 30))
    }
    const PLENTY: Option<u64> = Some(100 * GB);

    #[test]
    fn nothing_happens_in_a_normal_hour() {
        assert!(guard().check(secs(H), secs(60), PLENTY).is_empty());
    }

    #[test]
    fn warns_ten_minutes_before_three_hours_once_then_stops() {
        let mut g = guard();
        assert!(g.check(secs(3 * H - 601), secs(5), PLENTY).is_empty());
        let w = g.check(secs(3 * H - 600), secs(5), PLENTY);
        assert!(matches!(&w[..], [Verdict::Warn(m)] if m.contains("10 min")));
        assert!(g.check(secs(3 * H - 300), secs(5), PLENTY).is_empty());
        let s = g.check(secs(3 * H), secs(5), PLENTY);
        assert!(
            matches!(&s[..], [Verdict::Stop(m)] if m.contains("3 h") && m.contains("--max-hours"))
        );
    }

    #[test]
    fn longer_limit_is_honoured_and_zero_is_unlimited() {
        let mut g = Guard::new(Limits::from_config(5.0, 0));
        assert!(g.check(secs(4 * H), secs(0), PLENTY).is_empty());
        assert!(matches!(
            &g.check(secs(5 * H), secs(0), PLENTY)[..],
            [Verdict::Stop(_)]
        ));
        let mut g = Guard::new(Limits::from_config(0.0, 0));
        assert!(g.check(secs(100 * H), secs(100 * H), PLENTY).is_empty());
    }

    #[test]
    fn thirty_quiet_minutes_stop_it_with_a_warning_before() {
        let mut g = guard();
        assert!(g.check(secs(H), secs(24 * 60), PLENTY).is_empty());
        let w = g.check(secs(H), secs(25 * 60), PLENTY);
        assert!(matches!(&w[..], [Verdict::Warn(m)] if m.contains("5 min")));
        let s = g.check(secs(H), secs(30 * 60), PLENTY);
        assert!(matches!(&s[..], [Verdict::Stop(m)] if m.contains("no speech")));
    }

    #[test]
    fn speech_after_the_warning_rearms_it() {
        let mut g = guard();
        assert_eq!(g.check(secs(H), secs(26 * 60), PLENTY).len(), 1);
        assert!(g.check(secs(H), secs(10), PLENTY).is_empty());
        assert_eq!(g.check(secs(2 * H), secs(26 * 60), PLENTY).len(), 1);
    }

    #[test]
    fn low_disk_turns_audio_off_once_and_very_low_stops() {
        let mut g = guard();
        let v = g.check(secs(60), secs(1), Some(9 * GB));
        assert!(matches!(&v[..], [Verdict::AudioOff(_)]));
        assert!(g.check(secs(120), secs(1), Some(9 * GB)).is_empty());
        let v = g.check(secs(180), secs(1), Some(4 * GB));
        assert!(matches!(&v[..], [Verdict::Stop(m)] if m.contains("disk")));
    }

    #[test]
    fn unreadable_disk_does_not_stop_anything() {
        assert!(guard().check(secs(60), secs(1), None).is_empty());
    }

    #[test]
    fn free_bytes_reads_a_real_volume_and_a_missing_child() {
        let d = tempfile::tempdir().unwrap();
        assert!(free_bytes(d.path()).unwrap() > 0);
        assert!(free_bytes(&d.path().join("not/created/yet")).unwrap() > 0);
    }
}
