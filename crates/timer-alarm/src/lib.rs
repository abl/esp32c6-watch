//! Pure, `no_std`, zero-alloc countdown timer and repeating alarm engine for the
//! watch, plus binary flash persistence and compact Ask-agent wire codecs.
//!
//! All timekeeping is driven by wall-clock seconds since 2000-01-01 00:00:00
//! (local time from the external PCF85063A RTC), so timers and alarms stay
//! accurate across AOD light-sleep where `embassy_time` pauses. NTP clock jumps
//! rebase active countdown timers via [`Engine::on_clock_jump`] so syncing the
//! RTC never prematurely expires or stretches a running countdown.

#![cfg_attr(not(test), no_std)]

use core::fmt::Write as _;
use heapless::String;

/// Maximum concurrent countdown timers.
pub const MAX_TIMERS: usize = 4;
/// Maximum stored alarms.
pub const MAX_ALARMS: usize = 6;
/// Maximum label length (printable ASCII).
pub const LABEL_CAP: usize = 20;
/// Maximum timer duration: 23h 59m 59s.
pub const MAX_TIMER_SECS: u32 = 86_399;
/// Snooze interval in seconds (5 minutes).
pub const SNOOZE_SECS: u32 = 5 * 60;
/// Auto-silence timeout if a ringing alert is never dismissed (60 seconds).
pub const RING_TIMEOUT_SECS: u32 = 60;
/// Maximum length of the compact `X-Watch-Schedule` header string.
pub const SCHEDULE_HEADER_CAP: usize = 320;

/// Binary persistence record magic and fixed byte size (`SWALM1`).
/// Layout:
///   0..6   magic `SWALM1`
///   6      count (0..=MAX_ALARMS)
///   7..    MAX_ALARMS * 25 bytes per slot:
///            +0 flags (bit 0 = used, bit 1 = enabled)
///            +1 hour (0..=23)
///            +2 minute (0..=59)
///            +3 days bitmask (0..=0x7F; bit 0 = Sun .. bit 6 = Sat)
///            +4 label_len (0..=20)
///            +5..25 label bytes (zero-padded)
///   last 2 little-endian additive u16 checksum (matching `config.rs`)
pub const ALARM_MAGIC: [u8; 6] = *b"SWALM1";
const ALARM_SLOT_BYTES: usize = 5 + LABEL_CAP;
pub const ALARM_REC_LEN: usize = 6 + 1 + MAX_ALARMS * ALARM_SLOT_BYTES + 2;

/// Local wall-clock date/time (year 2000..=2099).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WallTime {
    pub year: u16,   // e.g. 2026
    pub month: u8,   // 1..=12
    pub day: u8,     // 1..=31
    pub hour: u8,    // 0..=23
    pub minute: u8,  // 0..=59
    pub second: u8,  // 0..=59
    pub weekday: u8, // 0=Sun, 1=Mon, ..., 6=Sat
}

impl WallTime {
    /// Construct from year (2000..=2099), month (1..=12), day (1..=31), and
    /// time-of-day. Always derives `weekday` from the Gregorian calendar so a
    /// stale RTC weekday register can never mis-fire weekday alarms.
    pub fn from_ymd_hms(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Self {
        let year = year.clamp(2000, 2099);
        let month = month.clamp(1, 12);
        let day = day.clamp(1, days_in_month(year, month));
        let hour = hour.min(23);
        let minute = minute.min(59);
        let second = second.min(59);
        let weekday = weekday_from_date(year, month, day);
        Self { year, month, day, hour, minute, second, weekday }
    }

    /// Seconds since 2000-01-01 00:00:00 local time.
    pub fn to_secs(self) -> u64 {
        let days = days_since_2000(self.year, self.month, self.day) as u64;
        days * 86_400 + self.hour as u64 * 3_600 + self.minute as u64 * 60 + self.second as u64
    }

    /// Unique minute identifier (`day_index << 11 | (hour * 60 + minute)`).
    pub fn day_minute_key(self) -> u32 {
        let days = days_since_2000(self.year, self.month, self.day);
        (days << 11) | (self.hour as u32 * 60 + self.minute as u32)
    }
}

/// True if `year` is a Gregorian leap year.
pub const fn is_leap_year(year: u16) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Number of days in `(year, month)` where `month` is 1..=12.
pub const fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Days elapsed since 2000-01-01 (2000-01-01 -> 0).
pub const fn days_since_2000(year: u16, month: u8, day: u8) -> u32 {
    let mut y = 2000u16;
    let mut days = 0u32;
    while y < year {
        days += if is_leap_year(y) { 366 } else { 365 };
        y += 1;
    }
    let mut m = 1u8;
    while m < month {
        days += days_in_month(year, m) as u32;
        m += 1;
    }
    days + day.saturating_sub(1) as u32
}

/// Day of week for a Gregorian date: 0 = Sunday, 1 = Monday, ..., 6 = Saturday.
/// 2000-01-01 was a Saturday (6).
pub const fn weekday_from_date(year: u16, month: u8, day: u8) -> u8 {
    ((days_since_2000(year, month, day) + 6) % 7) as u8
}

/// Bitmask of repeat weekdays: bit 0 = Sun, bit 1 = Mon, ..., bit 6 = Sat.
/// `0` means a one-shot alarm (fires once at the next occurrence, then disables).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct DayMask(pub u8);

impl DayMask {
    pub const ONCE: DayMask = DayMask(0x00);
    pub const SUN: u8 = 1 << 0;
    pub const MON: u8 = 1 << 1;
    pub const TUE: u8 = 1 << 2;
    pub const WED: u8 = 1 << 3;
    pub const THU: u8 = 1 << 4;
    pub const FRI: u8 = 1 << 5;
    pub const SAT: u8 = 1 << 6;
    pub const WEEKDAYS: DayMask = DayMask(Self::MON | Self::TUE | Self::WED | Self::THU | Self::FRI); // 0x3E
    pub const WEEKENDS: DayMask = DayMask(Self::SUN | Self::SAT); // 0x41
    pub const DAILY: DayMask = DayMask(0x7F);

    pub const fn new(bits: u8) -> Self {
        Self(bits & 0x7F)
    }

    pub const fn bits(self) -> u8 {
        self.0 & 0x7F
    }

    pub const fn is_once(self) -> bool {
        self.bits() == 0
    }

    pub const fn has_day(self, weekday: u8) -> bool {
        weekday < 7 && (self.0 & (1 << weekday)) != 0
    }

    pub const fn toggle_day(self, weekday: u8) -> Self {
        if weekday < 7 {
            Self((self.0 ^ (1 << weekday)) & 0x7F)
        } else {
            self
        }
    }

    /// True if this alarm should ring on `weekday` (0=Sun..6=Sat).
    /// A one-shot alarm matches any day.
    pub const fn matches(self, weekday: u8) -> bool {
        self.is_once() || self.has_day(weekday)
    }

    /// Short human-readable summary: "Once", "Weekdays", "Weekends", "Every day",
    /// or abbreviated days like "Mon Wed Fri".
    pub fn format_short(self) -> String<24> {
        let mut s = String::new();
        let b = self.bits();
        let preset = match b {
            0x00 => Some("Once"),
            0x3E => Some("Weekdays"),
            0x41 => Some("Weekends"),
            0x7F => Some("Every day"),
            _ => None,
        };
        if let Some(p) = preset {
            let _ = s.push_str(p);
            return s;
        }
        const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        let mut first = true;
        for d in 0..7u8 {
            if self.has_day(d) {
                if !first {
                    let _ = s.push(' ');
                }
                first = false;
                let _ = s.push_str(NAMES[d as usize]);
            }
        }
        s
    }
}

/// Countdown timer slot.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TimerSlot {
    pub id: u8,
    pub active: bool,
    pub paused: bool,
    pub duration_secs: u32,
    pub remaining_secs: u32,
    pub end_wall_secs: u64,
    pub label: String<LABEL_CAP>,
}

impl TimerSlot {
    pub const fn empty(id: u8) -> Self {
        Self {
            id,
            active: false,
            paused: false,
            duration_secs: 0,
            remaining_secs: 0,
            end_wall_secs: 0,
            label: String::new(),
        }
    }

    /// Live remaining seconds at `now_secs`.
    pub fn remaining(&self, now_secs: u64) -> u32 {
        if !self.active {
            return 0;
        }
        if self.paused {
            self.remaining_secs
        } else {
            self.end_wall_secs.saturating_sub(now_secs).min(MAX_TIMER_SECS as u64) as u32
        }
    }

    /// Progress fraction remaining in `0.0..=1.0`.
    pub fn progress(&self, now_secs: u64) -> f32 {
        if !self.active || self.duration_secs == 0 {
            return 0.0;
        }
        (self.remaining(now_secs) as f32 / self.duration_secs as f32).clamp(0.0, 1.0)
    }
}

/// Repeating or one-shot alarm slot.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AlarmSlot {
    pub used: bool,
    pub enabled: bool,
    pub hour: u8,
    pub minute: u8,
    pub days: DayMask,
    pub label: String<LABEL_CAP>,
    pub snooze_until_secs: u64,
    pub last_fired_key: u32,
}

impl AlarmSlot {
    pub const fn empty() -> Self {
        Self {
            used: false,
            enabled: false,
            hour: 8,
            minute: 0,
            days: DayMask::ONCE,
            label: String::new(),
            snooze_until_secs: 0,
            last_fired_key: u32::MAX,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AlertKind {
    Timer,
    Alarm,
}

/// Currently ringing timer or alarm alert.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ActiveAlert {
    pub kind: AlertKind,
    pub slot_idx: usize,
    pub title: String<24>,
    pub subtitle: String<28>,
    pub started_at_secs: u64,
    /// Duration of the timer that fired (used if user taps "+1 MIN" / restart).
    pub timer_duration_secs: u32,
}

/// Events produced by [`Engine::tick`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TickEvent {
    None,
    /// A timer or alarm just triggered; caller should wake screen, show alert, and chime.
    Triggered(AlertKind),
    /// A ringing alert auto-timed-out after [`RING_TIMEOUT_SECS`]; caller should
    /// dismiss the overlay and leave a missed-alert notification in the shade.
    TimedOut(AlertKind),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EngineError {
    Full,
    InvalidDuration,
    InvalidTime,
    NotFound,
}

/// Parsed command from the Ask agent (`watch_cmds` field).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum WatchCmd {
    StartTimer { duration_secs: u32, label: String<LABEL_CAP> },
    CancelTimer { target: Target },
    PauseTimer { target: Target },
    ResumeTimer { target: Target },
    SetAlarm { hour: u8, minute: u8, days: DayMask, label: String<LABEL_CAP> },
    EnableAlarm { target: AlarmTarget },
    DisableAlarm { target: AlarmTarget },
    DeleteAlarm { target: AlarmTarget },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Target {
    All,
    Slot(u8), // 1-based slot index
    Label(String<LABEL_CAP>),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AlarmTarget {
    All,
    Slot(u8), // 1-based alarm index
    Time { hour: u8, minute: u8 },
    Label(String<LABEL_CAP>),
}

/// Summary of applying one or more Ask agent commands.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct ApplySummary {
    pub applied: u8,
    pub alarms_dirty: bool,
    pub timers_changed: bool,
}

/// Complete timer + alarm state machine.
pub struct Engine {
    pub timers: [TimerSlot; MAX_TIMERS],
    pub alarms: [AlarmSlot; MAX_ALARMS],
    pub ringing: Option<ActiveAlert>,
    alarms_dirty: bool,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub const fn new() -> Self {
        Self {
            timers: [
                TimerSlot::empty(1),
                TimerSlot::empty(2),
                TimerSlot::empty(3),
                TimerSlot::empty(4),
            ],
            alarms: [
                AlarmSlot::empty(),
                AlarmSlot::empty(),
                AlarmSlot::empty(),
                AlarmSlot::empty(),
                AlarmSlot::empty(),
                AlarmSlot::empty(),
            ],
            ringing: None,
            alarms_dirty: false,
        }
    }

    /// True if alarms have changed since the last [`Self::take_alarms_dirty`].
    pub fn take_alarms_dirty(&mut self) -> bool {
        let d = self.alarms_dirty;
        self.alarms_dirty = false;
        d
    }

    /// True if any countdown timer is actively running (not paused).
    pub fn has_running_timer(&self) -> bool {
        self.timers.iter().any(|t| t.active && !t.paused)
    }

    /// True if any countdown timer exists (running or paused).
    pub fn has_any_timer(&self) -> bool {
        self.timers.iter().any(|t| t.active)
    }

    /// Count of active timers (running or paused).
    pub fn active_timer_count(&self) -> usize {
        self.timers.iter().filter(|t| t.active).count()
    }

    /// True if any alarm is enabled or snoozed.
    pub fn has_armed_alarm(&self) -> bool {
        self.alarms
            .iter()
            .any(|a| a.used && (a.enabled || a.snooze_until_secs > 0))
    }

    /// Count of configured alarms (enabled or disabled).
    pub fn alarm_count(&self) -> usize {
        self.alarms.iter().filter(|a| a.used).count()
    }

    /// True if an alert is currently ringing.
    pub fn is_ringing(&self) -> bool {
        self.ringing.is_some()
    }

    /// Rebase running timers when NTP updates the wall clock so a clock jump
    /// never expires or stretches an in-flight countdown.
    pub fn on_clock_jump(&mut self, old_wall_secs: u64, new_wall_secs: u64) {
        for t in &mut self.timers {
            if t.active && !t.paused {
                let rem = t.end_wall_secs.saturating_sub(old_wall_secs);
                t.end_wall_secs = new_wall_secs.saturating_add(rem);
            }
        }
        for a in &mut self.alarms {
            if a.used && a.snooze_until_secs > 0 {
                let rem = a.snooze_until_secs.saturating_sub(old_wall_secs);
                a.snooze_until_secs = new_wall_secs.saturating_add(rem);
            }
        }
        if let Some(alert) = &mut self.ringing {
            let elapsed = old_wall_secs.saturating_sub(alert.started_at_secs);
            alert.started_at_secs = new_wall_secs.saturating_sub(elapsed);
        }
    }

    // === Timer operations ====================================================

    /// Start a new countdown timer. Returns its 1-based slot id.
    pub fn start_timer(
        &mut self,
        duration_secs: u32,
        label: &str,
        now_secs: u64,
    ) -> Result<u8, EngineError> {
        if duration_secs == 0 || duration_secs > MAX_TIMER_SECS {
            return Err(EngineError::InvalidDuration);
        }
        let slot = self
            .timers
            .iter_mut()
            .find(|t| !t.active)
            .ok_or(EngineError::Full)?;
        slot.active = true;
        slot.paused = false;
        slot.duration_secs = duration_secs;
        slot.remaining_secs = duration_secs;
        slot.end_wall_secs = now_secs.saturating_add(duration_secs as u64);
        slot.label = sanitize_label(label);
        Ok(slot.id)
    }

    /// Pause a running timer by 1-based id.
    pub fn pause_timer(&mut self, id: u8, now_secs: u64) -> Result<(), EngineError> {
        let slot = self.timer_mut(id)?;
        if !slot.paused {
            slot.remaining_secs = slot.remaining(now_secs).max(1);
            slot.paused = true;
        }
        Ok(())
    }

    /// Resume a paused timer by 1-based id.
    pub fn resume_timer(&mut self, id: u8, now_secs: u64) -> Result<(), EngineError> {
        let slot = self.timer_mut(id)?;
        if slot.paused {
            slot.end_wall_secs = now_secs.saturating_add(slot.remaining_secs as u64);
            slot.paused = false;
        }
        Ok(())
    }

    /// Toggle pause/resume on a timer by 1-based id.
    pub fn toggle_timer(&mut self, id: u8, now_secs: u64) -> Result<(), EngineError> {
        let paused = self.timer_mut(id)?.paused;
        if paused {
            self.resume_timer(id, now_secs)
        } else {
            self.pause_timer(id, now_secs)
        }
    }

    /// Add `extra_secs` (e.g. 60 for +1 min) to an active timer.
    pub fn add_timer_secs(
        &mut self,
        id: u8,
        extra_secs: u32,
        now_secs: u64,
    ) -> Result<(), EngineError> {
        let slot = self.timer_mut(id)?;
        let cur_rem = slot.remaining(now_secs);
        let next_rem = cur_rem.saturating_add(extra_secs).min(MAX_TIMER_SECS);
        slot.duration_secs = slot.duration_secs.max(next_rem);
        slot.remaining_secs = next_rem;
        if !slot.paused {
            slot.end_wall_secs = now_secs.saturating_add(next_rem as u64);
        }
        Ok(())
    }

    /// Cancel an active timer by 1-based id.
    pub fn cancel_timer(&mut self, id: u8) -> Result<(), EngineError> {
        let slot = self.timer_mut(id)?;
        slot.active = false;
        slot.paused = false;
        slot.duration_secs = 0;
        slot.remaining_secs = 0;
        slot.end_wall_secs = 0;
        slot.label.clear();
        Ok(())
    }

    fn timer_mut(&mut self, id: u8) -> Result<&mut TimerSlot, EngineError> {
        self.timers
            .iter_mut()
            .find(|t| t.active && t.id == id)
            .ok_or(EngineError::NotFound)
    }

    /// Return the active timer with the smallest remaining time (for the clock face badge).
    pub fn soonest_timer(&self, now_secs: u64) -> Option<&TimerSlot> {
        self.timers
            .iter()
            .filter(|t| t.active)
            .min_by_key(|t| (t.paused, t.remaining(now_secs)))
    }

    // === Alarm operations ====================================================

    /// Create a new alarm, or update an existing alarm with the exact same
    /// `(hour, minute, days)` if one exists. Returns the 0-based slot index.
    pub fn set_alarm(
        &mut self,
        hour: u8,
        minute: u8,
        days: DayMask,
        label: &str,
    ) -> Result<usize, EngineError> {
        if hour > 23 || minute > 59 {
            return Err(EngineError::InvalidTime);
        }
        let clean = sanitize_label(label);
        if let Some(idx) = self.alarms.iter().position(|a| {
            a.used && a.hour == hour && a.minute == minute && a.days == days
        }) {
            let a = &mut self.alarms[idx];
            a.enabled = true;
            if !clean.is_empty() {
                a.label = clean;
            }
            a.snooze_until_secs = 0;
            self.alarms_dirty = true;
            return Ok(idx);
        }
        let idx = self
            .alarms
            .iter()
            .position(|a| !a.used)
            .ok_or(EngineError::Full)?;
        self.alarms[idx] = AlarmSlot {
            used: true,
            enabled: true,
            hour,
            minute,
            days,
            label: clean,
            snooze_until_secs: 0,
            last_fired_key: u32::MAX,
        };
        self.alarms_dirty = true;
        Ok(idx)
    }

    /// Update an existing alarm slot in place (0-based index).
    pub fn update_alarm(
        &mut self,
        idx: usize,
        hour: u8,
        minute: u8,
        days: DayMask,
        enabled: bool,
        label: Option<&str>,
    ) -> Result<(), EngineError> {
        if hour > 23 || minute > 59 {
            return Err(EngineError::InvalidTime);
        }
        let a = self.alarms.get_mut(idx).ok_or(EngineError::NotFound)?;
        if !a.used {
            return Err(EngineError::NotFound);
        }
        a.hour = hour;
        a.minute = minute;
        a.days = days;
        a.enabled = enabled;
        if let Some(lbl) = label {
            a.label = sanitize_label(lbl);
        }
        a.snooze_until_secs = 0;
        a.last_fired_key = u32::MAX;
        self.alarms_dirty = true;
        Ok(())
    }

    /// Toggle an alarm's enabled flag (0-based index).
    pub fn toggle_alarm(&mut self, idx: usize) -> Result<bool, EngineError> {
        let a = self.alarms.get_mut(idx).ok_or(EngineError::NotFound)?;
        if !a.used {
            return Err(EngineError::NotFound);
        }
        a.enabled = !a.enabled;
        a.snooze_until_secs = 0;
        self.alarms_dirty = true;
        Ok(a.enabled)
    }

    /// Delete an alarm slot (0-based index) and compact the array so indices stay contiguous.
    pub fn delete_alarm(&mut self, idx: usize) -> Result<(), EngineError> {
        if idx >= MAX_ALARMS || !self.alarms[idx].used {
            return Err(EngineError::NotFound);
        }
        for i in idx..MAX_ALARMS - 1 {
            self.alarms[i] = self.alarms[i + 1].clone();
        }
        self.alarms[MAX_ALARMS - 1] = AlarmSlot::empty();
        // If an alarm was ringing at a shifted slot, adjust its slot_idx safely.
        if let Some(alert) = &mut self.ringing {
            if alert.kind == AlertKind::Alarm {
                if alert.slot_idx == idx {
                    self.ringing = None;
                } else if alert.slot_idx > idx {
                    alert.slot_idx -= 1;
                }
            }
        }
        self.alarms_dirty = true;
        Ok(())
    }

    /// Find the next upcoming enabled alarm relative to `now`, returning
    /// `(slot_idx, minutes_until)`.
    pub fn next_alarm(&self, now: WallTime) -> Option<(usize, u32)> {
        let now_min = now.hour as u32 * 60 + now.minute as u32;
        let mut best: Option<(usize, u32)> = None;
        for (idx, a) in self.alarms.iter().enumerate() {
            if !a.used || !a.enabled {
                continue;
            }
            let target_min = a.hour as u32 * 60 + a.minute as u32;
            for day_off in 0..8u32 {
                let wd = ((now.weekday as u32 + day_off) % 7) as u8;
                if !a.days.matches(wd) {
                    continue;
                }
                if day_off == 0 && target_min <= now_min {
                    continue;
                }
                let mins = day_off * 1440 + target_min - now_min;
                if best.is_none_or(|(_, b)| mins < b) {
                    best = Some((idx, mins));
                }
                break;
            }
        }
        best
    }

    // === Tick & Alert lifecycle ==============================================

    /// Advance the engine to `now` (call at ~1 Hz when timers/alarms exist).
    pub fn tick(&mut self, now: WallTime) -> TickEvent {
        let now_secs = now.to_secs();

        // 1. Check auto-timeout on an already ringing alert.
        if let Some(alert) = &self.ringing {
            if now_secs.saturating_sub(alert.started_at_secs) >= RING_TIMEOUT_SECS as u64 {
                let kind = alert.kind;
                self.ringing = None;
                return TickEvent::TimedOut(kind);
            }
            return TickEvent::None;
        }

        // 2. Check running countdown timers.
        for (idx, t) in self.timers.iter_mut().enumerate() {
            if t.active && !t.paused && now_secs >= t.end_wall_secs {
                let dur = t.duration_secs;
                let lbl = t.label.clone();
                t.active = false;
                t.paused = false;
                t.remaining_secs = 0;
                t.end_wall_secs = 0;
                t.label.clear();

                let mut title = String::new();
                let _ = title.push_str("TIMER DONE");
                let mut subtitle = String::new();
                if !lbl.is_empty() {
                    let _ = subtitle.push_str(lbl.as_str());
                } else {
                    let dur_s = format_duration(dur);
                    let _ = write!(subtitle, "{} countdown", dur_s.as_str());
                }
                self.ringing = Some(ActiveAlert {
                    kind: AlertKind::Timer,
                    slot_idx: idx,
                    title,
                    subtitle,
                    started_at_secs: now_secs,
                    timer_duration_secs: dur,
                });
                return TickEvent::Triggered(AlertKind::Timer);
            }
        }

        // 3. Check snoozed alarms first.
        for (idx, a) in self.alarms.iter_mut().enumerate() {
            if a.used && a.snooze_until_secs > 0 && now_secs >= a.snooze_until_secs {
                a.snooze_until_secs = 0;
                let title = format_time_12h(a.hour, a.minute);
                let mut subtitle = String::new();
                if !a.label.is_empty() {
                    let _ = subtitle.push_str(a.label.as_str());
                } else {
                    let _ = subtitle.push_str("Snoozed alarm");
                }
                self.ringing = Some(ActiveAlert {
                    kind: AlertKind::Alarm,
                    slot_idx: idx,
                    title,
                    subtitle,
                    started_at_secs: now_secs,
                    timer_duration_secs: 0,
                });
                return TickEvent::Triggered(AlertKind::Alarm);
            }
        }

        // 4. Check scheduled alarms against local wall-clock `(weekday, hour, minute)`.
        let key = now.day_minute_key();
        for (idx, a) in self.alarms.iter_mut().enumerate() {
            if !a.used || !a.enabled {
                continue;
            }
            if a.hour == now.hour
                && a.minute == now.minute
                && a.days.matches(now.weekday)
                && a.last_fired_key != key
            {
                a.last_fired_key = key;
                a.snooze_until_secs = 0;
                if a.days.is_once() {
                    a.enabled = false;
                    self.alarms_dirty = true;
                }
                let title = format_time_12h(a.hour, a.minute);
                let mut subtitle = String::new();
                if !a.label.is_empty() {
                    let _ = subtitle.push_str(a.label.as_str());
                } else {
                    let days_s = a.days.format_short();
                    let _ = write!(subtitle, "{} alarm", days_s.as_str());
                }
                self.ringing = Some(ActiveAlert {
                    kind: AlertKind::Alarm,
                    slot_idx: idx,
                    title,
                    subtitle,
                    started_at_secs: now_secs,
                    timer_duration_secs: 0,
                });
                return TickEvent::Triggered(AlertKind::Alarm);
            }
        }

        TickEvent::None
    }

    /// Dismiss the currently ringing alert.
    pub fn dismiss_ringing(&mut self) -> bool {
        self.ringing.take().is_some()
    }

    /// Snooze an alarm (+5 min) or add +1 min to a finished timer.
    pub fn snooze_ringing(&mut self, now_secs: u64) -> bool {
        let Some(alert) = self.ringing.take() else {
            return false;
        };
        match alert.kind {
            AlertKind::Alarm => {
                if let Some(a) = self.alarms.get_mut(alert.slot_idx) {
                    if a.used {
                        a.snooze_until_secs = now_secs.saturating_add(SNOOZE_SECS as u64);
                    }
                }
                true
            }
            AlertKind::Timer => {
                let lbl = alert.subtitle;
                let _ = self.start_timer(60, lbl.as_str(), now_secs);
                true
            }
        }
    }

    // === Compact watchface badge =============================================

    /// Compact string for the clock face chip:
    /// - Running timer takes priority: e.g. `"09:42"` (returns `(text, is_timer = true)`).
    /// - Else next armed alarm: e.g. `"ALM 8:30A"` (returns `(text, is_timer = false)`).
    /// - Else `None`.
    pub fn watchface_badge(&self, now: WallTime) -> Option<(String<20>, bool)> {
        let now_secs = now.to_secs();
        if let Some(t) = self.soonest_timer(now_secs) {
            let mut s = String::new();
            let rem = format_duration(t.remaining(now_secs));
            if t.paused {
                let _ = write!(s, "II {}", rem.as_str());
            } else {
                let _ = s.push_str(rem.as_str());
            }
            return Some((s, true));
        }
        if let Some((idx, _)) = self.next_alarm(now) {
            let a = &self.alarms[idx];
            let mut s = String::new();
            let h12 = hour12(a.hour);
            let ap = if a.hour < 12 { 'A' } else { 'P' };
            let _ = write!(s, "ALM {}:{:02}{}", h12, a.minute, ap);
            return Some((s, false));
        }
        None
    }

    // === Flash persistence ===================================================

    /// Encode all alarms into a fixed-size checksummed record (`SWALM1`).
    pub fn encode_alarms(&self) -> [u8; ALARM_REC_LEN] {
        let mut buf = [0u8; ALARM_REC_LEN];
        buf[..6].copy_from_slice(&ALARM_MAGIC);
        let count = self.alarms.iter().filter(|a| a.used).count() as u8;
        buf[6] = count;
        for (i, a) in self.alarms.iter().enumerate() {
            let base = 7 + i * ALARM_SLOT_BYTES;
            if a.used {
                buf[base] = 0x01 | if a.enabled { 0x02 } else { 0x00 };
                buf[base + 1] = a.hour.min(23);
                buf[base + 2] = a.minute.min(59);
                buf[base + 3] = a.days.bits();
                let lb = a.label.as_bytes();
                let n = lb.len().min(LABEL_CAP);
                buf[base + 4] = n as u8;
                buf[base + 5..base + 5 + n].copy_from_slice(&lb[..n]);
            }
        }
        let sum = checksum(&buf[..ALARM_REC_LEN - 2]);
        buf[ALARM_REC_LEN - 2..].copy_from_slice(&sum.to_le_bytes());
        buf
    }

    /// Decode a checksummed `SWALM1` record into `self.alarms`. Returns `false`
    /// on bad magic or checksum (leaving existing alarms untouched).
    pub fn decode_alarms(&mut self, buf: &[u8]) -> bool {
        if buf.len() < ALARM_REC_LEN || buf[..6] != ALARM_MAGIC {
            return false;
        }
        let stored = u16::from_le_bytes([buf[ALARM_REC_LEN - 2], buf[ALARM_REC_LEN - 1]]);
        if stored != checksum(&buf[..ALARM_REC_LEN - 2]) {
            return false;
        }
        let mut next: [AlarmSlot; MAX_ALARMS] = core::array::from_fn(|_| AlarmSlot::empty());
        let mut out = 0usize;
        for i in 0..MAX_ALARMS {
            let base = 7 + i * ALARM_SLOT_BYTES;
            let flags = buf[base];
            if flags & 0x01 == 0 {
                continue;
            }
            let hour = buf[base + 1];
            let minute = buf[base + 2];
            if hour > 23 || minute > 59 {
                continue;
            }
            let days = DayMask::new(buf[base + 3]);
            let n = (buf[base + 4] as usize).min(LABEL_CAP);
            let raw_lbl = core::str::from_utf8(&buf[base + 5..base + 5 + n]).unwrap_or("");
            next[out] = AlarmSlot {
                used: true,
                enabled: flags & 0x02 != 0,
                hour,
                minute,
                days,
                label: sanitize_label(raw_lbl),
                snooze_until_secs: 0,
                last_fired_key: u32::MAX,
            };
            out += 1;
        }
        self.alarms = next;
        self.alarms_dirty = false;
        true
    }

    // === Ask agent wire protocol =============================================

    /// Encode current timers & alarms into the compact `X-Watch-Schedule` header
    /// sent with `/v1/chat/completions` requests:
    ///   `T<id>=<rem>/<dur>/<r|p>/<label>;A<1..6>=<HH>:<MM>/<mask_hex>/<1|0>/<label>`
    pub fn encode_schedule(&self, now_secs: u64) -> String<SCHEDULE_HEADER_CAP> {
        let mut out: String<SCHEDULE_HEADER_CAP> = String::new();
        for t in &self.timers {
            if !t.active {
                continue;
            }
            let mut item: String<64> = String::new();
            let state = if t.paused { 'p' } else { 'r' };
            let _ = write!(
                item,
                "T{}={}/{}/{}/",
                t.id,
                t.remaining(now_secs),
                t.duration_secs,
                state
            );
            push_wire_label(&mut item, t.label.as_str());
            if !out.is_empty() && out.len() + 1 + item.len() > SCHEDULE_HEADER_CAP {
                break;
            }
            if !out.is_empty() {
                let _ = out.push(';');
            }
            let _ = out.push_str(item.as_str());
        }
        for (i, a) in self.alarms.iter().enumerate() {
            if !a.used {
                continue;
            }
            let mut item: String<64> = String::new();
            let en = if a.enabled { 1 } else { 0 };
            let _ = write!(
                item,
                "A{}={:02}:{:02}/{:02x}/{}/",
                i + 1,
                a.hour,
                a.minute,
                a.days.bits(),
                en
            );
            push_wire_label(&mut item, a.label.as_str());
            if !out.is_empty() && out.len() + 1 + item.len() > SCHEDULE_HEADER_CAP {
                break;
            }
            if !out.is_empty() {
                let _ = out.push(';');
            }
            let _ = out.push_str(item.as_str());
        }
        out
    }

    /// Parse and apply a semicolon-separated `watch_cmds` string returned by
    /// `cloud/watch-agent`. Unknown or malformed entries are skipped safely.
    pub fn apply_watch_cmds(&mut self, raw: &str, now_secs: u64) -> ApplySummary {
        let mut summary = ApplySummary::default();
        for part in raw.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some(cmd) = parse_watch_cmd(part) {
                if self.apply_one(cmd, now_secs, &mut summary) {
                    summary.applied = summary.applied.saturating_add(1);
                }
            }
        }
        summary
    }

    fn apply_one(&mut self, cmd: WatchCmd, now_secs: u64, summary: &mut ApplySummary) -> bool {
        match cmd {
            WatchCmd::StartTimer { duration_secs, label } => {
                if self.start_timer(duration_secs, label.as_str(), now_secs).is_ok() {
                    summary.timers_changed = true;
                    return true;
                }
                false
            }
            WatchCmd::CancelTimer { target } => {
                let ids = self.matching_timer_ids(&target);
                let mut ok = false;
                for id in ids.into_iter().flatten() {
                    if self.cancel_timer(id).is_ok() {
                        summary.timers_changed = true;
                        ok = true;
                    }
                }
                ok
            }
            WatchCmd::PauseTimer { target } => {
                let ids = self.matching_timer_ids(&target);
                let mut ok = false;
                for id in ids.into_iter().flatten() {
                    if self.pause_timer(id, now_secs).is_ok() {
                        summary.timers_changed = true;
                        ok = true;
                    }
                }
                ok
            }
            WatchCmd::ResumeTimer { target } => {
                let ids = self.matching_timer_ids(&target);
                let mut ok = false;
                for id in ids.into_iter().flatten() {
                    if self.resume_timer(id, now_secs).is_ok() {
                        summary.timers_changed = true;
                        ok = true;
                    }
                }
                ok
            }
            WatchCmd::SetAlarm { hour, minute, days, label } => {
                if self.set_alarm(hour, minute, days, label.as_str()).is_ok() {
                    summary.alarms_dirty = true;
                    return true;
                }
                false
            }
            WatchCmd::EnableAlarm { target } => {
                let mut ok = false;
                for idx in self.matching_alarm_indices(&target).into_iter().flatten() {
                    if self.alarms[idx].used {
                        self.alarms[idx].enabled = true;
                        self.alarms[idx].snooze_until_secs = 0;
                        self.alarms_dirty = true;
                        summary.alarms_dirty = true;
                        ok = true;
                    }
                }
                ok
            }
            WatchCmd::DisableAlarm { target } => {
                let mut ok = false;
                for idx in self.matching_alarm_indices(&target).into_iter().flatten() {
                    if self.alarms[idx].used {
                        self.alarms[idx].enabled = false;
                        self.alarms[idx].snooze_until_secs = 0;
                        self.alarms_dirty = true;
                        summary.alarms_dirty = true;
                        ok = true;
                    }
                }
                ok
            }
            WatchCmd::DeleteAlarm { target } => {
                // Delete from highest index downward so compaction doesn't shift remaining matches.
                let matches = self.matching_alarm_indices(&target);
                let mut ok = false;
                for idx in matches.into_iter().rev().flatten() {
                    if self.delete_alarm(idx).is_ok() {
                        summary.alarms_dirty = true;
                        ok = true;
                    }
                }
                ok
            }
        }
    }

    fn matching_timer_ids(&self, target: &Target) -> [Option<u8>; MAX_TIMERS] {
        let mut out = [None; MAX_TIMERS];
        let mut k = 0;
        for t in &self.timers {
            if !t.active {
                continue;
            }
            let hit = match target {
                Target::All => true,
                Target::Slot(id) => t.id == *id,
                Target::Label(q) => eq_ascii_ignore_case(t.label.as_str(), q.as_str()),
            };
            if hit && k < MAX_TIMERS {
                out[k] = Some(t.id);
                k += 1;
            }
        }
        out
    }

    fn matching_alarm_indices(&self, target: &AlarmTarget) -> [Option<usize>; MAX_ALARMS] {
        let mut out = [None; MAX_ALARMS];
        let mut k = 0;
        for (i, a) in self.alarms.iter().enumerate() {
            if !a.used {
                continue;
            }
            let hit = match target {
                AlarmTarget::All => true,
                AlarmTarget::Slot(n) => (*n as usize) == i + 1,
                AlarmTarget::Time { hour, minute } => a.hour == *hour && a.minute == *minute,
                AlarmTarget::Label(q) => eq_ascii_ignore_case(a.label.as_str(), q.as_str()),
            };
            if hit && k < MAX_ALARMS {
                out[k] = Some(i);
                k += 1;
            }
        }
        out
    }
}

/// Parse one compact watch command:
/// - `T+<secs>|<label>` (e.g. `T+600|Pasta` or `T+600|`)
/// - `T-<*|#id|label>` (e.g. `T-*`, `T-#1`, `T-Pasta`)
/// - `Tp<*|#id|label>` (pause timer)
/// - `Tr<*|#id|label>` (resume timer)
/// - `A+<HH>:<MM>:<mask_hex>|<label>` (e.g. `A+08:30:3e|Work`)
/// - `Ae<*|#id|HH:MM|label>` (enable alarm)
/// - `Ad<*|#id|HH:MM|label>` (disable alarm)
/// - `A-<*|#id|HH:MM|label>` (delete alarm)
pub fn parse_watch_cmd(s: &str) -> Option<WatchCmd> {
    let b = s.as_bytes();
    if b.len() < 3 {
        return None;
    }
    match (b[0], b[1]) {
        (b'T', b'+') => {
            let rest = &s[2..];
            let (secs_str, lbl) = match rest.split_once('|') {
                Some((a, b)) => (a, b),
                None => (rest, ""),
            };
            let secs: u32 = secs_str.parse().ok()?;
            if secs == 0 || secs > MAX_TIMER_SECS {
                return None;
            }
            Some(WatchCmd::StartTimer { duration_secs: secs, label: sanitize_label(lbl) })
        }
        (b'T', b'-') => Some(WatchCmd::CancelTimer { target: parse_timer_target(&s[2..])? }),
        (b'T', b'p') => Some(WatchCmd::PauseTimer { target: parse_timer_target(&s[2..])? }),
        (b'T', b'r') => Some(WatchCmd::ResumeTimer { target: parse_timer_target(&s[2..])? }),
        (b'A', b'+') => {
            let rest = &s[2..];
            let (spec, lbl) = match rest.split_once('|') {
                Some((a, b)) => (a, b),
                None => (rest, ""),
            };
            let mut parts = spec.split(':');
            let hour: u8 = parts.next()?.parse().ok()?;
            let minute: u8 = parts.next()?.parse().ok()?;
            let mask_hex = parts.next()?;
            if hour > 23 || minute > 59 || parts.next().is_some() {
                return None;
            }
            let mask = u8::from_str_radix(mask_hex, 16).ok()?;
            Some(WatchCmd::SetAlarm {
                hour,
                minute,
                days: DayMask::new(mask),
                label: sanitize_label(lbl),
            })
        }
        (b'A', b'e') => Some(WatchCmd::EnableAlarm { target: parse_alarm_target(&s[2..])? }),
        (b'A', b'd') => Some(WatchCmd::DisableAlarm { target: parse_alarm_target(&s[2..])? }),
        (b'A', b'-') => Some(WatchCmd::DeleteAlarm { target: parse_alarm_target(&s[2..])? }),
        _ => None,
    }
}

fn parse_timer_target(s: &str) -> Option<Target> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s == "*" {
        return Some(Target::All);
    }
    if let Some(num) = s.strip_prefix('#') {
        let id: u8 = num.parse().ok()?;
        return if (1..=MAX_TIMERS as u8).contains(&id) {
            Some(Target::Slot(id))
        } else {
            None
        };
    }
    if let Ok(id) = s.parse::<u8>() {
        if (1..=MAX_TIMERS as u8).contains(&id) {
            return Some(Target::Slot(id));
        }
    }
    let lbl = sanitize_label(s);
    if lbl.is_empty() {
        None
    } else {
        Some(Target::Label(lbl))
    }
}

fn parse_alarm_target(s: &str) -> Option<AlarmTarget> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s == "*" {
        return Some(AlarmTarget::All);
    }
    if let Some(num) = s.strip_prefix('#') {
        let id: u8 = num.parse().ok()?;
        return if (1..=MAX_ALARMS as u8).contains(&id) {
            Some(AlarmTarget::Slot(id))
        } else {
            None
        };
    }
    if let Some((hh, mm)) = s.split_once(':') {
        if let (Ok(hour), Ok(minute)) = (hh.parse::<u8>(), mm.parse::<u8>()) {
            if hour <= 23 && minute <= 59 {
                return Some(AlarmTarget::Time { hour, minute });
            }
        }
    }
    let lbl = sanitize_label(s);
    if lbl.is_empty() {
        None
    } else {
        Some(AlarmTarget::Label(lbl))
    }
}

// === Formatting & Sanitization ===============================================

/// 24-hour `0..=23` -> 12-hour `1..=12`.
pub const fn hour12(hour: u8) -> u8 {
    match hour % 12 {
        0 => 12,
        h => h,
    }
}

/// Format seconds as `MM:SS` (under 1 hour) or `H:MM:SS` (1 hour or more).
pub fn format_duration(secs: u32) -> String<12> {
    let mut s = String::new();
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let sec = secs % 60;
    if h > 0 {
        let _ = write!(s, "{}:{:02}:{:02}", h, m, sec);
    } else {
        let _ = write!(s, "{:02}:{:02}", m, sec);
    }
    s
}

/// Format `(hour, minute)` in 12-hour clock, e.g. `"8:30 AM"`, `"12:00 PM"`.
pub fn format_time_12h(hour: u8, minute: u8) -> String<24> {
    let mut s = String::new();
    let ap = if hour < 12 { "AM" } else { "PM" };
    let _ = write!(s, "{}:{:02} {}", hour12(hour), minute.min(59), ap);
    s
}

/// Sanitize a label to printable ASCII without wire delimiters (`;`, `|`, `/`).
pub fn sanitize_label(raw: &str) -> String<LABEL_CAP> {
    let mut out = String::new();
    let trimmed = raw.trim();
    for c in trimmed.chars() {
        let c = match c {
            ';' | '|' | '/' => ' ',
            ' '..='~' => c,
            _ => continue,
        };
        if c == ' ' && (out.is_empty() || out.ends_with(' ')) {
            continue;
        }
        if out.push(c).is_err() {
            break;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn push_wire_label<const N: usize>(out: &mut String<N>, label: &str) {
    for c in label.chars() {
        if matches!(c, ' '..='~') && !matches!(c, ';' | '|' | '/') {
            if out.push(c).is_err() {
                break;
            }
        }
    }
}

fn eq_ascii_ignore_case(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn checksum(buf: &[u8]) -> u16 {
    buf.iter().map(|&b| b as u16).fold(0u16, u16::wrapping_add)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_weekdays_and_leap_years() {
        // 2000-01-01 was Saturday (6)
        assert_eq!(weekday_from_date(2000, 1, 1), 6);
        // 2026-12-25 is Friday (5)
        assert_eq!(weekday_from_date(2026, 12, 25), 5);
        // 2024-02-29 was Thursday (4)
        assert_eq!(weekday_from_date(2024, 2, 29), 4);
        // 2026-08-24 is Monday (1)
        assert_eq!(weekday_from_date(2026, 8, 24), 1);
        // 2026-08-30 is Sunday (0)
        assert_eq!(weekday_from_date(2026, 8, 30), 0);
        assert!(is_leap_year(2024));
        assert!(!is_leap_year(2026));
    }

    #[test]
    fn timer_countdown_pause_resume_and_trigger() {
        let mut eng = Engine::new();
        let t0 = WallTime::from_ymd_hms(2026, 12, 25, 18, 0, 0);
        let id = eng.start_timer(600, "Pasta", t0.to_secs()).unwrap();
        assert_eq!(id, 1);
        assert!(eng.has_running_timer());
        assert_eq!(eng.timers[0].remaining(t0.to_secs() + 120), 480);

        // Pause at +120s -> 480s left
        eng.pause_timer(id, t0.to_secs() + 120).unwrap();
        assert!(!eng.has_running_timer());
        assert_eq!(eng.timers[0].remaining(t0.to_secs() + 500), 480);

        // Resume at +500s -> expires at +980s
        eng.resume_timer(id, t0.to_secs() + 500).unwrap();
        assert_eq!(eng.timers[0].remaining(t0.to_secs() + 979), 1);
        let t_almost = WallTime::from_ymd_hms(2026, 12, 25, 18, 16, 19);
        assert_eq!(eng.tick(t_almost), TickEvent::None);

        let t_done = WallTime::from_ymd_hms(2026, 12, 25, 18, 16, 20);
        assert_eq!(eng.tick(t_done), TickEvent::Triggered(AlertKind::Timer));
        assert!(eng.is_ringing());
        assert_eq!(eng.ringing.as_ref().unwrap().title, "TIMER DONE");
        assert_eq!(eng.ringing.as_ref().unwrap().subtitle, "Pasta");
        assert!(!eng.has_any_timer());

        // +1 min snooze on finished timer starts a fresh 60s timer
        assert!(eng.snooze_ringing(t_done.to_secs()));
        assert!(!eng.is_ringing());
        assert_eq!(eng.active_timer_count(), 1);
        assert_eq!(eng.timers[0].remaining(t_done.to_secs()), 60);
    }

    #[test]
    fn ntp_clock_jump_preserves_remaining_timer() {
        let mut eng = Engine::new();
        let old = WallTime::from_ymd_hms(2020, 1, 1, 0, 0, 0).to_secs();
        let id = eng.start_timer(600, "", old).unwrap();
        // 30s pass, then NTP jumps clock forward 6 years
        let before_jump = old + 30;
        let after_jump = WallTime::from_ymd_hms(2026, 12, 25, 18, 0, 0).to_secs();
        eng.on_clock_jump(before_jump, after_jump);
        assert_eq!(eng.timers[(id - 1) as usize].remaining(after_jump), 570);
    }

    #[test]
    fn weekday_alarm_fires_mon_fri_and_skips_weekend() {
        let mut eng = Engine::new();
        eng.set_alarm(8, 30, DayMask::WEEKDAYS, "School").unwrap();
        assert!(eng.take_alarms_dirty());

        // Friday 2026-12-25 08:30:00 -> fires!
        let fri = WallTime::from_ymd_hms(2026, 12, 25, 8, 30, 0);
        assert_eq!(fri.weekday, 5);
        assert_eq!(eng.tick(fri), TickEvent::Triggered(AlertKind::Alarm));
        assert_eq!(eng.ringing.as_ref().unwrap().title, "8:30 AM");
        assert_eq!(eng.ringing.as_ref().unwrap().subtitle, "School");
        eng.dismiss_ringing();

        // Still Friday 08:30:45 -> must NOT double-fire in the same minute!
        let fri_late = WallTime::from_ymd_hms(2026, 12, 25, 8, 30, 45);
        assert_eq!(eng.tick(fri_late), TickEvent::None);

        // Saturday 2026-12-26 08:30:00 -> skipped!
        let sat = WallTime::from_ymd_hms(2026, 12, 26, 8, 30, 0);
        assert_eq!(sat.weekday, 6);
        assert_eq!(eng.tick(sat), TickEvent::None);

        // Sunday 2026-12-27 08:30:00 -> skipped!
        let sun = WallTime::from_ymd_hms(2026, 12, 27, 8, 30, 0);
        assert_eq!(sun.weekday, 0);
        assert_eq!(eng.tick(sun), TickEvent::None);

        // Monday 2026-12-28 08:30:00 -> fires again!
        let mon = WallTime::from_ymd_hms(2026, 12, 28, 8, 30, 0);
        assert_eq!(mon.weekday, 1);
        assert_eq!(eng.tick(mon), TickEvent::Triggered(AlertKind::Alarm));
        // Repeating alarm remains enabled
        assert!(eng.alarms[0].enabled);
    }

    #[test]
    fn oneshot_alarm_disables_after_firing_and_snooze_works() {
        let mut eng = Engine::new();
        eng.set_alarm(7, 15, DayMask::ONCE, "Flight").unwrap();
        let _ = eng.take_alarms_dirty();

        let t = WallTime::from_ymd_hms(2026, 12, 25, 7, 15, 0);
        assert_eq!(eng.tick(t), TickEvent::Triggered(AlertKind::Alarm));
        assert!(!eng.alarms[0].enabled);
        assert!(eng.take_alarms_dirty());

        // Snooze -> rings again 5 minutes later at 7:20:00
        assert!(eng.snooze_ringing(t.to_secs()));
        assert_eq!(eng.tick(WallTime::from_ymd_hms(2026, 12, 25, 7, 19, 59)), TickEvent::None);
        assert_eq!(
            eng.tick(WallTime::from_ymd_hms(2026, 12, 25, 7, 20, 0)),
            TickEvent::Triggered(AlertKind::Alarm)
        );
    }

    #[test]
    fn ringing_auto_timeout() {
        let mut eng = Engine::new();
        let t0 = WallTime::from_ymd_hms(2026, 12, 25, 12, 0, 0);
        eng.start_timer(10, "Tea", t0.to_secs()).unwrap();
        let t_fire = WallTime::from_ymd_hms(2026, 12, 25, 12, 0, 10);
        assert_eq!(eng.tick(t_fire), TickEvent::Triggered(AlertKind::Timer));
        let t_timeout = WallTime::from_ymd_hms(2026, 12, 25, 12, 1, 10);
        assert_eq!(eng.tick(t_timeout), TickEvent::TimedOut(AlertKind::Timer));
        assert!(!eng.is_ringing());
    }

    #[test]
    fn flash_encode_decode_roundtrip_and_corruption() {
        let mut eng = Engine::new();
        eng.set_alarm(8, 30, DayMask::WEEKDAYS, "Wake up").unwrap();
        eng.set_alarm(21, 0, DayMask::DAILY, "Bedtime").unwrap();
        eng.toggle_alarm(1).unwrap();

        let bytes = eng.encode_alarms();
        let mut restored = Engine::new();
        assert!(restored.decode_alarms(&bytes));
        assert_eq!(restored.alarm_count(), 2);
        assert_eq!(restored.alarms[0].hour, 8);
        assert_eq!(restored.alarms[0].minute, 30);
        assert_eq!(restored.alarms[0].days, DayMask::WEEKDAYS);
        assert!(restored.alarms[0].enabled);
        assert_eq!(restored.alarms[0].label, "Wake up");
        assert!(!restored.alarms[1].enabled);
        assert_eq!(restored.alarms[1].label, "Bedtime");

        // Corrupt a byte -> checksum fails, existing state preserved
        let mut bad = bytes;
        bad[10] ^= 0xFF;
        assert!(!restored.decode_alarms(&bad));
        assert_eq!(restored.alarm_count(), 2);
    }

    #[test]
    fn ask_wire_commands_and_schedule_encoding() {
        let mut eng = Engine::new();
        let now = WallTime::from_ymd_hms(2026, 12, 25, 18, 0, 0).to_secs();

        let sum = eng.apply_watch_cmds("T+600|Pasta;A+08:30:3e|School", now);
        assert_eq!(sum.applied, 2);
        assert!(sum.timers_changed);
        assert!(sum.alarms_dirty);

        let sched = eng.encode_schedule(now + 8);
        assert_eq!(sched, "T1=592/600/r/Pasta;A1=08:30/3e/1/School");

        // Pause, disable, cancel via commands
        let sum2 = eng.apply_watch_cmds("TpPasta;Ad08:30", now + 10);
        assert_eq!(sum2.applied, 2);
        assert!(eng.timers[0].paused);
        assert!(!eng.alarms[0].enabled);

        let sum3 = eng.apply_watch_cmds("T-*;A-#1", now + 20);
        assert_eq!(sum3.applied, 2);
        assert_eq!(eng.active_timer_count(), 0);
        assert_eq!(eng.alarm_count(), 0);
    }

    #[test]
    fn day_mask_and_time_formatting() {
        assert_eq!(DayMask::ONCE.format_short(), "Once");
        assert_eq!(DayMask::WEEKDAYS.format_short(), "Weekdays");
        assert_eq!(DayMask::WEEKENDS.format_short(), "Weekends");
        assert_eq!(DayMask::DAILY.format_short(), "Every day");
        assert_eq!(DayMask::new(DayMask::MON | DayMask::WED | DayMask::FRI).format_short(), "Mon Wed Fri");
        assert_eq!(format_time_12h(0, 5), "12:05 AM");
        assert_eq!(format_time_12h(8, 30), "8:30 AM");
        assert_eq!(format_time_12h(12, 0), "12:00 PM");
        assert_eq!(format_time_12h(20, 45), "8:45 PM");
        assert_eq!(format_duration(600), "10:00");
        assert_eq!(format_duration(3661), "1:01:01");
    }
}
