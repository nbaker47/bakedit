//! 20-20-20 eye-break timer: every 20 minutes, look 20 feet away for 20 seconds.
//!
//! Drawn in the bottom status bar directly to the left of the git branch indicator.
//! Left-clicking pauses/resumes (or finishes an active break early); right-clicking
//! resets the 20-minute work cycle.

use std::time::{Duration, Instant};

use bakedit_core::Theme;

use crate::ui::Style;

/// Work interval before each eye break (20 minutes).
pub const WORK_DURATION: Duration = Duration::from_secs(20 * 60);

/// Duration of each eye break (20 seconds).
pub const BREAK_DURATION: Duration = Duration::from_secs(20);

/// State transitions reported by [`EyeTimer::tick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EyeTimerEvent {
    /// The displayed second changed; redraw the status bar.
    Tick,
    /// Work interval elapsed; the 20-second eye break just started.
    BreakStarted,
    /// The 20-second eye break finished; a fresh 20-minute work cycle started.
    BreakFinished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Working { deadline: Instant },
    Break { deadline: Instant },
    Paused { remaining: Duration },
}

/// Pure state machine for the 20-20-20 eye-break countdown.
#[derive(Debug, Clone)]
pub struct EyeTimer {
    phase: Phase,
    last_shown_secs: u64,
}

impl EyeTimer {
    /// Start a new 20-minute work countdown from `now`.
    pub fn new(now: Instant) -> Self {
        Self {
            phase: Phase::Working { deadline: now + WORK_DURATION },
            last_shown_secs: WORK_DURATION.as_secs(),
        }
    }

    /// Remaining whole seconds (rounded up so `20:00` shows at start and `0:01` just before 0).
    pub fn remaining_secs(&self, now: Instant) -> u64 {
        let rem = match self.phase {
            Phase::Working { deadline } | Phase::Break { deadline } => deadline.saturating_duration_since(now),
            Phase::Paused { remaining } => remaining,
        };
        if rem.is_zero() {
            0
        } else {
            rem.as_secs() + u64::from(rem.subsec_nanos() > 0)
        }
    }

    /// Whether the timer is currently in the 20-second eye-break phase.
    pub fn is_on_break(&self) -> bool {
        matches!(self.phase, Phase::Break { .. })
    }

    /// Whether the timer is paused.
    pub fn is_paused(&self) -> bool {
        matches!(self.phase, Phase::Paused { .. })
    }

    /// Advance the timer to `now` and report whether the UI should redraw or notify.
    pub fn tick(&mut self, now: Instant) -> Option<EyeTimerEvent> {
        match self.phase {
            Phase::Working { deadline } if now >= deadline => {
                self.phase = Phase::Break { deadline: now + BREAK_DURATION };
                self.last_shown_secs = BREAK_DURATION.as_secs();
                Some(EyeTimerEvent::BreakStarted)
            }
            Phase::Break { deadline } if now >= deadline => {
                self.phase = Phase::Working { deadline: now + WORK_DURATION };
                self.last_shown_secs = WORK_DURATION.as_secs();
                Some(EyeTimerEvent::BreakFinished)
            }
            Phase::Working { .. } | Phase::Break { .. } => {
                let shown = self.remaining_secs(now);
                if shown != self.last_shown_secs {
                    self.last_shown_secs = shown;
                    Some(EyeTimerEvent::Tick)
                } else {
                    None
                }
            }
            Phase::Paused { .. } => None,
        }
    }

    /// Earliest instant when the displayed second or phase will next change, or `None` if paused.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let deadline = match self.phase {
            Phase::Working { deadline } | Phase::Break { deadline } => deadline,
            Phase::Paused { .. } => return None,
        };
        let rem = deadline.saturating_duration_since(now);
        if rem.is_zero() {
            return Some(now);
        }
        // Wake right when the displayed ceiling-second drops by 1.
        let sub = rem.subsec_nanos();
        let wait = if sub > 0 { Duration::from_nanos(u64::from(sub)) } else { Duration::from_secs(1) };
        Some(now + wait)
    }

    /// Left-click action: pause/resume while working, or end an active break and restart 20:00.
    pub fn toggle_pause(&mut self, now: Instant) {
        match self.phase {
            Phase::Working { deadline } => {
                let remaining = deadline.saturating_duration_since(now);
                self.phase = Phase::Paused { remaining };
                self.last_shown_secs = self.remaining_secs(now);
            }
            Phase::Paused { remaining } => {
                let remaining = if remaining.is_zero() { WORK_DURATION } else { remaining };
                self.phase = Phase::Working { deadline: now + remaining };
                self.last_shown_secs = self.remaining_secs(now);
            }
            Phase::Break { .. } => self.reset(now),
        }
    }

    /// Right-click action: restart a fresh 20-minute work cycle from `now`.
    pub fn reset(&mut self, now: Instant) {
        self.phase = Phase::Working { deadline: now + WORK_DURATION };
        self.last_shown_secs = WORK_DURATION.as_secs();
    }

    /// Formatted status-bar label and style for the current phase.
    pub fn badge(&self, now: Instant, nerd_font: bool, theme: &Theme) -> (String, Style) {
        let bg = theme.status_bar_bg;
        let icon = if nerd_font { "\u{f06e} " } else { "20/20 " };
        let secs = self.remaining_secs(now);
        match self.phase {
            Phase::Working { .. } => {
                let text = format!("{icon}{}:{:02}", secs / 60, secs % 60);
                // Gentle warning colour during the final minute before a break.
                let fg = if secs <= 60 { theme.warning } else { theme.text_muted };
                (text, Style::colors(fg, bg))
            }
            Phase::Break { .. } => {
                let text = format!(" {icon}20ft {secs}s ");
                (text, Style::colors(theme.background, theme.warning).bold())
            }
            Phase::Paused { .. } => {
                let text = format!("{icon}{}:{:02} ‖", secs / 60, secs % 60);
                (text, Style::colors(theme.text_muted, bg))
            }
        }
    }
}

/// Candidate system sound paths for a break transition on macOS and Linux.
pub fn chime_candidates(event: EyeTimerEvent) -> &'static [&'static str] {
    match event {
        EyeTimerEvent::BreakStarted => &[
            "/System/Library/Sounds/Glass.aiff",
            "/usr/share/sounds/freedesktop/stereo/complete.oga",
            "/usr/share/sounds/freedesktop/stereo/bell.oga",
        ],
        EyeTimerEvent::BreakFinished => &[
            "/System/Library/Sounds/Ping.aiff",
            "/usr/share/sounds/freedesktop/stereo/message-new-instant.oga",
            "/usr/share/sounds/freedesktop/stereo/message.oga",
            "/usr/share/sounds/freedesktop/stereo/bell.oga",
        ],
        EyeTimerEvent::Tick => &[],
    }
}

/// Play a gentle non-blocking chime for break start/finish (macOS `afplay`, Linux
/// `canberra-gtk-play` / `pw-play` / `paplay`, with a `/dev/tty` BEL fallback that
/// also works over SSH). No-op in tests.
pub fn play_chime(event: EyeTimerEvent) {
    #[cfg(not(test))]
    {
        if matches!(event, EyeTimerEvent::Tick) {
            return;
        }
        let _ = std::thread::Builder::new().name("bakedit-eye-chime".into()).spawn(move || {
            let played = try_play_os_chime(event);
            if !played {
                // Terminal BEL fallback works on any OS and over SSH.
                if let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") {
                    let _ = std::io::Write::write_all(&mut tty, b"\x07");
                }
            }
        });
    }
    #[cfg(test)]
    let _ = event;
}

#[cfg(not(test))]
fn try_play_os_chime(event: EyeTimerEvent) -> bool {
    use std::path::Path;
    use std::process::{Command, Stdio};

    let run = |program: &str, args: &[&str]| -> bool {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };

    if cfg!(target_os = "macos") {
        if let Some(sound) = chime_candidates(event).iter().copied().find(|p| Path::new(p).exists()) {
            return run("/usr/bin/afplay", &["-v", "1.0", sound]);
        }
        return false;
    }

    // Linux / BSD: prefer libcanberra event sounds, then PipeWire / PulseAudio on freedesktop audio.
    let event_id = match event {
        EyeTimerEvent::BreakStarted => "complete",
        EyeTimerEvent::BreakFinished => "message-new-instant",
        EyeTimerEvent::Tick => return true,
    };
    if run("canberra-gtk-play", &["-i", event_id]) {
        return true;
    }
    if let Some(sound) = chime_candidates(event).iter().copied().find(|p| Path::new(p).exists()) {
        for player in ["pw-play", "paplay", "aplay"] {
            if run(player, &[sound]) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_down_and_transitions_through_work_and_break() {
        let t0 = Instant::now();
        let mut timer = EyeTimer::new(t0);
        let theme = Theme::builtin();
        assert_eq!(timer.remaining_secs(t0), 1200);
        assert_eq!(timer.badge(t0, false, &theme).0, "20/20 20:00");
        assert!(!timer.is_on_break());

        // 1 second elapsed -> 19:59
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(timer.tick(t1), Some(EyeTimerEvent::Tick));
        assert_eq!(timer.badge(t1, false, &theme).0, "20/20 19:59");
        assert_eq!(timer.tick(t1 + Duration::from_millis(200)), None);

        // Final minute switches colour to warning
        let t_warn = t0 + WORK_DURATION - Duration::from_secs(30);
        assert_eq!(timer.badge(t_warn, false, &theme).1.fg, Some(theme.warning));

        // At 20:00 -> enters 20-second break
        let t_break = t0 + WORK_DURATION;
        assert_eq!(timer.tick(t_break), Some(EyeTimerEvent::BreakStarted));
        assert!(timer.is_on_break());
        assert_eq!(timer.badge(t_break, false, &theme).0, " 20/20 20ft 20s ");

        // 20 seconds later -> back to 20:00 work
        let t_done = t_break + BREAK_DURATION;
        assert_eq!(timer.tick(t_done), Some(EyeTimerEvent::BreakFinished));
        assert!(!timer.is_on_break());
        assert_eq!(timer.remaining_secs(t_done), 1200);
    }

    #[test]
    fn pause_resume_and_reset() {
        let t0 = Instant::now();
        let mut timer = EyeTimer::new(t0);
        let theme = Theme::builtin();

        let t1 = t0 + Duration::from_secs(90);
        timer.toggle_pause(t1);
        assert!(timer.is_paused());
        assert_eq!(timer.next_deadline(t1), None);
        assert_eq!(timer.badge(t1 + Duration::from_secs(500), false, &theme).0, "20/20 18:30 ‖");

        // Resuming preserves remaining 18:30
        let t2 = t1 + Duration::from_secs(500);
        timer.toggle_pause(t2);
        assert!(!timer.is_paused());
        assert_eq!(timer.remaining_secs(t2), 1110);
        assert!(timer.next_deadline(t2).is_some());

        // Right-click reset restores full 20:00
        timer.reset(t2);
        assert_eq!(timer.remaining_secs(t2), 1200);
    }

    #[test]
    fn clicking_during_break_restarts_work_cycle() {
        let t0 = Instant::now();
        let mut timer = EyeTimer::new(t0);
        let t_break = t0 + WORK_DURATION;
        assert_eq!(timer.tick(t_break), Some(EyeTimerEvent::BreakStarted));
        timer.toggle_pause(t_break + Duration::from_secs(5));
        assert!(!timer.is_on_break());
        assert!(!timer.is_paused());
        assert_eq!(timer.remaining_secs(t_break + Duration::from_secs(5)), 1200);
    }
}
