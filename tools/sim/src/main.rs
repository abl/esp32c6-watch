use slint::platform::software_renderer::{
    LineBufferProvider, MinimalSoftwareWindow, RepaintBufferType,
};
use slint::platform::{Platform, WindowAdapter};
use slint::winit_030::winit::event::{ElementState, WindowEvent as WinitWindowEvent};
use slint::winit_030::winit::keyboard::{Key, NamedKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{Color, ComponentHandle, Model, ModelRc, Rgb8Pixel, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

slint::include_modules!();

#[cfg(feature = "cyd")]
const SCREEN_W: usize = 320;
#[cfg(feature = "cyd")]
const SCREEN_H: usize = 240;

#[cfg(not(feature = "cyd"))]
const SCREEN_W: usize = 410;
#[cfg(not(feature = "cyd"))]
const SCREEN_H: usize = 502;

// ---------------------------------------------------------------------------
// CLI options (stdlib-only parsing, zero extra crates)
// ---------------------------------------------------------------------------

struct CliOpts {
    page: i32,
    overlay: Option<String>,
    theme: i32,
    aod: bool,
    time_override: Option<(u32, u32, u32)>,
    launcher_page: i32,
    settings_page: i32,
    story_page: i32,
    screenshot: Option<PathBuf>,
}

impl Default for CliOpts {
    fn default() -> Self {
        Self {
            page: 0,
            overlay: None,
            theme: 0,
            aod: false,
            time_override: None,
            launcher_page: 0,
            settings_page: 0,
            story_page: 0,
            screenshot: None,
        }
    }
}

fn print_help() {
    let target = if cfg!(feature = "cyd") {
        "CYD (320x240)"
    } else {
        "Waveshare C6 (410x502)"
    };
    println!(
        "\
watch-sim — Desktop Slint UI simulator for {target}

USAGE:
  watch-sim [OPTIONS]

OPTIONS:
  --page <0..4>           Watchface page: 0=Clock 1=Sensors 2=System 3=Power 4=Mesh
  --overlay <name>        Open an overlay at startup:
                          launcher, settings, shade, climate, lights, energy, wled,
                          ping, ping-pulse, theme, power-menu, switcher, volume,
                          voice (or ask), message, sound, hunt, story,
                          timers, timers-active, alarms, alarm-edit, alert
  --theme <0..3|name>     Color scheme: 0/midnight, 1/paper, 2/amber, 3/violet
  --time <HH:MM[:SS]>     Pin clock time (deterministic screenshots)
  --aod                   Enable Always-On Display preview
  --launcher-page <n>     Initial launcher page index (default: 0)
  --settings-page <n>     Initial settings page index 0..6 (default: 0)
  --story-page <n>        Initial story page index 0..3 (default: 0)
  --screenshot <out.png>  Render headlessly to PNG (no GUI window) and exit 0
  -h, --help              Show this help message

INTERACTIVE KEYBOARD SHORTCUTS:
  Left / Right            Previous / next page (or overlay sub-page)
  Up / Down               Cycle launcher / settings / story pages
  1..5                    Jump to Clock / Sensors / System / Power / Mesh
  L                       Toggle Launcher
  S                       Toggle Settings
  N                       Toggle Notification Shade
  T                       Toggle Theme Picker   ([ / ] cycles theme directly)
  A                       Toggle AOD preview
  V                       Toggle Volume HUD
  P                       Toggle Power Menu
  Esc                     Return home (close all overlays & AOD)"
    );
}

fn parse_theme(raw: &str) -> Result<i32, String> {
    match raw.to_ascii_lowercase().as_str() {
        "0" | "midnight" => Ok(0),
        "1" | "paper" => Ok(1),
        "2" | "amber" => Ok(2),
        "3" | "violet" => Ok(3),
        _ => Err(format!(
            "invalid --theme '{raw}' (expected 0..3 or midnight|paper|amber|violet)"
        )),
    }
}

fn parse_time(raw: &str) -> Result<(u32, u32, u32), String> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return Err(format!("invalid --time '{raw}' (expected HH:MM or HH:MM:SS)"));
    }
    let h: u32 = parts[0]
        .parse()
        .map_err(|_| format!("invalid hour in --time '{raw}'"))?;
    let m: u32 = parts[1]
        .parse()
        .map_err(|_| format!("invalid minute in --time '{raw}'"))?;
    let s: u32 = if parts.len() == 3 {
        parts[2]
            .parse()
            .map_err(|_| format!("invalid second in --time '{raw}'"))?
    } else {
        0
    };
    if h > 23 || m > 59 || s > 59 {
        return Err(format!("out-of-range --time '{raw}'"));
    }
    Ok((h, m, s))
}

fn parse_args() -> Result<CliOpts, String> {
    let mut opts = CliOpts::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            "--page" => {
                let v = args.next().ok_or("--page requires a value (0..4)")?;
                let p: i32 = v.parse().map_err(|_| format!("invalid --page '{v}'"))?;
                if !(0..=4).contains(&p) {
                    return Err(format!("--page must be in 0..=4, got {p}"));
                }
                opts.page = p;
            }
            "--overlay" => {
                let v = args.next().ok_or("--overlay requires a name")?;
                opts.overlay = Some(v.to_ascii_lowercase());
            }
            "--theme" => {
                let v = args.next().ok_or("--theme requires a value")?;
                opts.theme = parse_theme(&v)?;
            }
            "--time" => {
                let v = args.next().ok_or("--time requires HH:MM[:SS]")?;
                opts.time_override = Some(parse_time(&v)?);
            }
            "--aod" => opts.aod = true,
            "--launcher-page" => {
                let v = args.next().ok_or("--launcher-page requires a value")?;
                opts.launcher_page = v
                    .parse()
                    .map_err(|_| format!("invalid --launcher-page '{v}'"))?;
            }
            "--settings-page" => {
                let v = args.next().ok_or("--settings-page requires a value")?;
                opts.settings_page = v
                    .parse::<i32>()
                    .map_err(|_| format!("invalid --settings-page '{v}'"))?
                    .clamp(0, 5);
            }
            "--story-page" => {
                let v = args.next().ok_or("--story-page requires a value")?;
                opts.story_page = v
                    .parse::<i32>()
                    .map_err(|_| format!("invalid --story-page '{v}'"))?
                    .clamp(0, 3);
            }
            "--screenshot" => {
                let v = args.next().ok_or("--screenshot requires an output path")?;
                opts.screenshot = Some(PathBuf::from(v));
            }
            other => return Err(format!("unknown argument '{other}' (try --help)")),
        }
    }
    Ok(opts)
}

// ---------------------------------------------------------------------------
// Headless software-renderer platform (zero windowing / GUI required)
// ---------------------------------------------------------------------------

struct HeadlessPlatform {
    window: Rc<MinimalSoftwareWindow>,
    clock: Rc<Cell<Duration>>,
}

impl Platform for HeadlessPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.clock.get()
    }
}

struct Rgb8Buffer {
    pixels: Vec<Rgb8Pixel>,
    width: usize,
}

impl LineBufferProvider for &mut Rgb8Buffer {
    type TargetPixel = Rgb8Pixel;

    fn process_line(
        &mut self,
        line: usize,
        range: core::ops::Range<usize>,
        render_fn: impl FnOnce(&mut [Self::TargetPixel]),
    ) {
        let base = line * self.width;
        render_fn(&mut self.pixels[base + range.start..base + range.end]);
    }
}

fn write_png(path: &PathBuf, width: u32, height: u32, pixels: &[Rgb8Pixel]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
        }
    }
    let file =
        File::create(path).map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder
        .write_header()
        .map_err(|e| format!("png header error: {e}"))?;

    let mut raw = Vec::with_capacity(pixels.len() * 3);
    for px in pixels {
        raw.push(px.r);
        raw.push(px.g);
        raw.push(px.b);
    }
    png_writer
        .write_image_data(&raw)
        .map_err(|e| format!("png write error: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Stdlib-only local time & date formatter
// ---------------------------------------------------------------------------

fn detect_utc_offset_secs() -> i64 {
    let Ok(out) = std::process::Command::new("date").arg("+%z").output() else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let s = s.trim();
    if s.len() != 5 {
        return 0;
    }
    let sign = match &s[0..1] {
        "+" => 1i64,
        "-" => -1i64,
        _ => return 0,
    };
    let hours: i64 = s[1..3].parse().unwrap_or(0);
    let mins: i64 = s[3..5].parse().unwrap_or(0);
    sign * (hours * 3600 + mins * 60)
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn current_local_clock(utc_offset_secs: i64) -> (u32, u32, u32, String) {
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let local = unix + utc_offset_secs;
    let days = local.div_euclid(86_400);
    let secs_of_day = local.rem_euclid(86_400) as u32;
    let h = secs_of_day / 3600;
    let m = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;

    // 1970-01-01 was Thursday (index 4 when 0 = Sun).
    const WD: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
    const MON: [&str; 12] = [
        "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
    ];
    let wd = WD[(days + 4).rem_euclid(7) as usize];
    let (_, month, day) = civil_from_days(days);
    let mon = MON[(month.saturating_sub(1) as usize).min(11)];
    (h, m, s, format!("{wd} {day:02} {mon}"))
}

fn apply_clock(ui: &WatchShell, h: u32, m: u32, s: u32, date: &str) {
    ui.set_time_text(format!("{h:02}:{m:02}").into());
    ui.set_seconds_text(format!("{s:02}").into());
    ui.set_minute_progress(s as f32 / 60.0);
    ui.set_date_text(date.into());
}

// ---------------------------------------------------------------------------
// App registry & mock watch state
// ---------------------------------------------------------------------------

struct SimApp {
    name: &'static str,
    icon_id: i32,
    accent: u32,
    section: u8, // 0 AUDIO, 1 GAMES, 2 SYSTEM
}

// Mirrors src/apps/registry.rs so every launcher tile & icon matches hardware.
const APPS: &[SimApp] = &[
    SimApp { name: "Snake",       icon_id: 0,  accent: 0x35e0b0, section: 1 }, // 0
    SimApp { name: "World Snake", icon_id: 1,  accent: 0x00ff80, section: 1 }, // 1
    SimApp { name: "2048",        icon_id: 2,  accent: 0xf0d000, section: 1 }, // 2
    SimApp { name: "Tetris",      icon_id: 3,  accent: 0x00d0f0, section: 1 }, // 3
    SimApp { name: "Flappy Bird", icon_id: 4,  accent: 0xffffff, section: 1 }, // 4
    SimApp { name: "Settings",    icon_id: 6,  accent: 0xc0ffc0, section: 2 }, // 5
    SimApp { name: "WLED",        icon_id: 9,  accent: 0xffd166, section: 2 }, // 6
    SimApp { name: "Hunt",        icon_id: 10, accent: 0xff7a3d, section: 1 }, // 7
    SimApp { name: "Energy",      icon_id: 11, accent: 0x35e0b0, section: 2 }, // 8
    SimApp { name: "Climate",     icon_id: 12, accent: 0xff9d5c, section: 2 }, // 9
    SimApp { name: "Ask",         icon_id: 7,  accent: 0xa78bfa, section: 0 }, // 10
    SimApp { name: "Sound",       icon_id: 8,  accent: 0x4fd6ff, section: 0 }, // 11
    SimApp { name: "Theme",       icon_id: 13, accent: 0xa78bfa, section: 2 }, // 12
    SimApp { name: "Lights",      icon_id: 14, accent: 0xffb454, section: 2 }, // 13
    SimApp { name: "Ping",        icon_id: 15, accent: 0xffd166, section: 2 }, // 14
    SimApp { name: "Story",       icon_id: 16, accent: 0xa78bfa, section: 0 }, // 15
    SimApp { name: "Message",     icon_id: 17, accent: 0x35e0b0, section: 0 }, // 16
];

fn color_hex(hex: u32) -> Color {
    Color::from_rgb_u8(((hex >> 16) & 0xff) as u8, ((hex >> 8) & 0xff) as u8, (hex & 0xff) as u8)
}

fn build_launcher_pages(slots_per_page: usize) -> (Vec<LauncherTile>, Vec<SharedString>) {
    let slots = slots_per_page.max(1);
    let mut items: Vec<(usize, &SimApp)> = APPS.iter().enumerate().collect();
    items.sort_by(|(_, a), (_, b)| {
        let a_settings = a.name == "Settings";
        let b_settings = b.name == "Settings";
        a_settings
            .cmp(&b_settings)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.name.cmp(b.name))
    });
    let mut tiles = Vec::new();
    let mut titles = Vec::new();
    for chunk in items.chunks(slots) {
        titles.push("APPS".into());
        for (idx, app) in chunk {
            tiles.push(LauncherTile {
                name: app.name.into(),
                accent: color_hex(app.accent),
                icon_id: app.icon_id,
                idx: *idx as i32,
                present: true,
            });
        }
        for _ in chunk.len()..slots {
            tiles.push(LauncherTile {
                name: "".into(),
                accent: Color::from_rgb_u8(0, 0, 0),
                icon_id: 0,
                idx: 0,
                present: false,
            });
        }
    }
    (tiles, titles)
}

struct MockModels {
    climate: Rc<VecModel<ClimateCard>>,
    notifs: Rc<VecModel<NotifCard>>,
    wifi_nets: Rc<VecModel<WifiNet>>,
    hunt_target: Rc<Cell<usize>>,
    kb_buf: Rc<RefCell<String>>,
    kb_plain: Rc<Cell<bool>>,
    cpu_fast: Rc<Cell<bool>>,
}

fn close_all_overlays(ui: &WatchShell) {
    ui.set_launcher_open(false);
    ui.set_settings_open(false);
    ui.set_shade_open(false);
    ui.set_climate_open(false);
    ui.set_lights_open(false);
    ui.set_energy_open(false);
    ui.set_wled_open(false);
    ui.set_ping_open(false);
    ui.set_ping_pulse_open(false);
    ui.set_theme_open(false);
    ui.set_timers_open(false);
    ui.set_alert_open(false);
    ui.set_power_menu_open(false);
    ui.set_switcher_open(false);
    ui.set_volume_overlay_open(false);
    ui.set_ask_open(false);
    ui.set_message_open(false);
    ui.set_mic_open(false);
    ui.set_hunt_open(false);
    ui.set_story_open(false);
    ui.set_aod(false);
}

fn open_overlay_by_name(ui: &WatchShell, name: &str) -> Result<(), String> {
    close_all_overlays(ui);
    match name {
        "launcher" => ui.set_launcher_open(true),
        "settings" => ui.set_settings_open(true),
        "shade" | "notifications" => ui.set_shade_open(true),
        "climate" => ui.set_climate_open(true),
        "lights" => ui.set_lights_open(true),
        "energy" => ui.set_energy_open(true),
        "wled" => ui.set_wled_open(true),
        "ping" => ui.set_ping_open(true),
        "ping-pulse" | "pulse" => {
            ui.set_ping_pulse_open(true);
            ui.set_ping_pulse_lit(true);
        }
        "theme" => ui.set_theme_open(true),
        "power-menu" | "power_menu" | "power" => ui.set_power_menu_open(true),
        "switcher" => ui.set_switcher_open(true),
        "volume" => ui.set_volume_overlay_open(true),
        "voice" | "ask" => {
            ui.set_voice_mode(0);
            ui.set_ask_open(true);
        }
        "message" => {
            ui.set_voice_mode(1);
            ui.set_message_open(true);
        }
        "sound" | "mic" => ui.set_mic_open(true),
        "hunt" => ui.set_hunt_open(true),
        "story" => ui.set_story_open(true),
        "timers" => {
            ui.set_timers_tab(0);
            ui.set_timers_view(0);
            ui.set_timer_has_active(false);
            ui.set_timer_custom_mins(10);
            ui.set_timers_open(true);
        }
        "timers-active" => {
            ui.set_timers_tab(0);
            ui.set_timers_view(0);
            ui.set_timer_has_active(true);
            ui.set_timer_active_id(1);
            ui.set_timer_count(2);
            ui.set_timer_slots_mask(0b0011);
            ui.set_timer_display(SharedString::from("09:42"));
            ui.set_timer_label(SharedString::from("Pasta"));
            ui.set_timer_progress(0.81);
            ui.set_timer_paused(false);
            ui.set_timers_open(true);
        }
        "alarms" => {
            let rows = vec![
                AlarmRow {
                    time_text: SharedString::from("8:30 AM"),
                    meta_text: SharedString::from("Weekdays \u{00b7} Wake up"),
                    enabled: true,
                    idx: 0,
                },
                AlarmRow {
                    time_text: SharedString::from("7:00 AM"),
                    meta_text: SharedString::from("Mon Wed Fri \u{00b7} Run"),
                    enabled: true,
                    idx: 1,
                },
                AlarmRow {
                    time_text: SharedString::from("9:00 PM"),
                    meta_text: SharedString::from("Every day \u{00b7} Bedtime"),
                    enabled: false,
                    idx: 2,
                },
            ];
            ui.set_alarm_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
            ui.set_alarm_count(3);
            ui.set_timers_tab(1);
            ui.set_timers_view(0);
            ui.set_timers_open(true);
        }
        "alarm-edit" => {
            ui.set_alarm_edit_idx(0);
            ui.set_alarm_edit_days(0x3E);
            ui.set_alarm_edit_step(5);
            ui.set_alarm_edit_time_text(SharedString::from("8:30 AM"));
            ui.set_alarm_edit_days_text(SharedString::from("Weekdays"));
            ui.set_timers_tab(1);
            ui.set_timers_view(2);
            ui.set_timers_open(true);
        }
        "alert" => {
            ui.set_alert_is_alarm(true);
            ui.set_alert_title(SharedString::from("8:30 AM"));
            ui.set_alert_subtitle(SharedString::from("Weekdays \u{00b7} Wake up"));
            ui.set_alert_lit(true);
            ui.set_alert_open(true);
        }
        _ => {
            return Err(format!(
                "unknown --overlay '{name}' (valid: launcher, settings, shade, climate, lights, energy, wled, ping, ping-pulse, theme, power-menu, switcher, volume, voice, ask, message, sound, hunt, story, timers, timers-active, alarms, alarm-edit, alert)"
            ));
        }
    }
    Ok(())
}

fn populate_mock_state(ui: &WatchShell, opts: &CliOpts, utc_offset_secs: i64) -> MockModels {
    // Clock & watchface chrome
    let (h, m, s, date) = match opts.time_override {
        Some((h, m, s)) => (h, m, s, "WED 29 JUL".to_string()),
        None => current_local_clock(utc_offset_secs),
    };
    apply_clock(ui, h, m, s, &date);
    ui.set_steps(4812);
    ui.set_weather_text("72\u{00b0}F Clear".into());
    ui.set_cpu_text("160 MHz".into());
    ui.set_gyro_on(false);
    ui.set_fam_known(true);
    ui.set_fam_holding(true);
    ui.set_fam_mood(1);
    ui.set_fam_hunger(20);
    ui.set_fam_stage(2);

    ui.set_battery_percent(87);
    ui.set_charging(false);
    ui.set_wifi_on(true);
    ui.set_ble_on(true);
    ui.set_mesh_peers(2);
    ui.set_suspended_count(3);
    ui.set_notif_unread(2);

    // Sensors page
    ui.set_accel_text("+0.02  -0.14  +0.99 g".into());
    ui.set_gyro_text("+0.4  -0.2  +0.1 \u{00b0}/s".into());
    ui.set_imu_temp_text("31.4 \u{00b0}C".into());
    ui.set_die_temp_text("36.8 \u{00b0}C".into());

    // System page + board identity
    ui.set_sigil_text("eldritch-lantern".into());
    ui.set_fw_text("v0.12.1 \u{00b7} sim".into());
    ui.set_build_text("Sim Preview \u{00b7} dev".into());
    ui.set_heap_text("78 KB free".into());
    ui.set_uptime_text("2d 06h 14m".into());
    ui.set_battery_text("87% \u{00b7} 4082 mV".into());
    if cfg!(feature = "cyd") {
        ui.set_board_chip("ESP32-C5".into());
        ui.set_board_mem("384 KB SRAM".into());
        ui.set_board_caps("ST7789 \u{00b7} Touch \u{00b7} WiFi".into());
        ui.set_backlight_dimmable(false);
    } else {
        ui.set_board_chip("ESP32-C6".into());
        ui.set_board_mem("512 KB SRAM".into());
        ui.set_board_caps("PMU \u{00b7} IMU \u{00b7} Audio \u{00b7} Touch".into());
        ui.set_backlight_dimmable(true);
    }
    ui.set_has_boot_key(true);
    ui.set_backlight_on(true);
    ui.set_brightness(0.8);

    // Power page
    ui.set_cpu_cell("160 MHz \u{00b7} 34 mA".into());
    ui.set_display_cell("80% \u{00b7} 28 mA".into());
    ui.set_wifi_cell("assoc \u{00b7} 42 mA".into());
    ui.set_ble_cell("adv \u{00b7} 12 mA".into());
    ui.set_imu_cell("sleep \u{00b7} 1 mA".into());
    ui.set_audio_cell("idle \u{00b7} 0 mA".into());
    ui.set_total_ma(117);
    ui.set_runtime_text("~6h 40m left".into());
    ui.set_left_hours(7);
    ui.set_lp_core_text("active \u{00b7} 10 Hz".into());
    ui.set_vbus_on(true);

    // Mesh page
    ui.set_mesh_self_text("eldritch-lantern \u{00b7} ch 6 \u{00b7} GW".into());
    let peers = vec![
        PeerRow {
            name: "mythic-throne".into(),
            rssi: "-54 dBm".into(),
            age: "2s".into(),
        },
        PeerRow {
            name: "obsidian-beacon".into(),
            rssi: "-68 dBm".into(),
            age: "9s".into(),
        },
    ];
    ui.set_mesh_rows(ModelRc::from(Rc::new(VecModel::from(peers))));

    // Launcher pages (dynamically chunked to 9 for C6 3x3 or 8 for CYD 4x2)
    let slots = ui.get_launcher_slots().max(1) as usize;
    let (tiles, titles) = build_launcher_pages(slots);
    let page_count = titles.len() as i32;
    ui.set_launcher_page_count(page_count);
    ui.set_launcher_page(opts.launcher_page.clamp(0, page_count.saturating_sub(1)));
    ui.set_launcher_titles(ModelRc::from(Rc::new(VecModel::from(titles))));
    ui.set_launcher_tiles(ModelRc::from(Rc::new(VecModel::from(tiles))));

    // WLED
    ui.set_wled_status("ready".into());

    // Hunt
    ui.set_hunt_seek("SEEK mythic-throne".into());
    ui.set_hunt_hero("WARMER".into());
    ui.set_hunt_arrow("\u{2191}".into());
    ui.set_hunt_bar(0.74);
    ui.set_hunt_rssi("-54 dBm".into());
    ui.set_hunt_bucket("NEAR".into());
    ui.set_hunt_hot(true);
    ui.set_hunt_warmer(true);
    ui.set_hunt_colder(false);
    ui.set_hunt_found(false);

    // Energy
    ui.set_energy_batt(84);
    ui.set_energy_solar_w(3420);
    ui.set_energy_grid_w(-1180);
    ui.set_energy_charging(true);
    ui.set_energy_conn(0);

    // Climate
    let climate_model = Rc::new(VecModel::from(vec![
        ClimateCard {
            id: 0,
            name: "Living Room".into(),
            cur: "71".into(),
            setpoint: 70.0,
            mode: 2,
            action: 2,
            min: 60.0,
            max: 82.0,
            step: 1.0,
            modes_mask: 0b00_1111,
            unit: "\u{00b0}F".into(),
        },
        ClimateCard {
            id: 1,
            name: "Bedroom".into(),
            cur: "68".into(),
            setpoint: 68.0,
            mode: 3,
            action: 0,
            min: 60.0,
            max: 82.0,
            step: 1.0,
            modes_mask: 0b00_1111,
            unit: "\u{00b0}F".into(),
        },
        ClimateCard {
            id: 2,
            name: "Office".into(),
            cur: "73".into(),
            setpoint: 72.0,
            mode: 1,
            action: 1,
            min: 60.0,
            max: 82.0,
            step: 1.0,
            modes_mask: 0b00_1111,
            unit: "\u{00b0}F".into(),
        },
    ]));
    ui.set_climate_cards(ModelRc::from(climate_model.clone()));
    ui.set_climate_conn(0);
    ui.set_climate_selected(-1);

    // Lights
    ui.set_lights_area("Living Room".into());
    ui.set_lights_on_count(3);
    ui.set_lights_total(5);
    ui.set_lights_status(1);
    ui.set_lights_pending(0);

    // Ping & Ping Pulse
    ui.set_ping_peer("mythic-throne".into());
    ui.set_ping_state(0);
    ui.set_ping_result("".into());
    ui.set_ping_cooling(false);
    ui.set_ping_pulse_from("mythic-throne".into());

    // Voice (Ask / Message)
    ui.set_voice_mode(0);
    ui.set_voice_state(3);
    ui.set_voice_level(0.35);
    ui.set_voice_transcript("What's the living room temperature?".into());
    ui.set_voice_answer("Living Room is 71\u{00b0}F, cooling to 70\u{00b0}F.".into());
    ui.set_voice_error("".into());

    // Sound spectrum (12 log-spaced bands, dBFS in [-60, 0])
    let bands: Vec<SpecBand> = [
        (-34.0, -26.0),
        (-24.0, -16.0),
        (-18.0, -10.0),
        (-15.0, -8.0),
        (-20.0, -12.0),
        (-23.0, -15.0),
        (-27.0, -19.0),
        (-31.0, -22.0),
        (-36.0, -28.0),
        (-40.0, -32.0),
        (-45.0, -37.0),
        (-50.0, -42.0),
    ]
    .iter()
    .map(|(level, peak)| SpecBand {
        level: *level,
        peak: *peak,
    })
    .collect();
    ui.set_mic_dbfs(-21.0);
    ui.set_mic_peak(-12.0);
    ui.set_mic_gain_db(6);
    ui.set_mic_spectrum(ModelRc::from(Rc::new(VecModel::from(bands))));

    // Story
    let chapters: Vec<StoryChapter> = [
        (1, "The Lantern at the Threshold", "10:15", false),
        (2, "Whispers in the Salt Crypt", "11:48", false),
        (3, "Bones of the Sunken Cathedral", "12:34", true),
        (4, "The Bell That Answered Twice", "14:02", false),
        (5, "Cinders of the Ninefold Ward", "09:50", false),
    ]
    .iter()
    .map(|(num, title, dur, cur)| StoryChapter {
        number: *num,
        title: (*title).into(),
        duration: (*dur).into(),
        playable: true,
        current: *cur,
    })
    .collect();
    ui.set_story_chapters(ModelRc::from(Rc::new(VecModel::from(chapters))));
    ui.set_story_more(7);
    ui.set_story_play_title("Bones of the Sunken Cathedral".into());
    ui.set_story_speaker("Varkas Emberhand".into());
    ui.set_story_speaker_kind(1);
    ui.set_story_progress(0.42);
    ui.set_story_elapsed("5:12".into());
    ui.set_story_total("12:34".into());
    ui.set_story_seg_index(37);
    ui.set_story_seg_count(128);
    ui.set_story_playing(true);
    ui.set_story_subject("Thessaly of the Ninefold Ward".into());
    ui.set_story_level("14".into());
    ui.set_story_xp("18,420 / 24,000".into());
    ui.set_story_gold("2,317".into());
    ui.set_story_location("Sunken Cathedral".into());
    ui.set_story_status("blessed by the drowned choir".into());
    ui.set_story_hp_text("112 / 140".into());
    ui.set_story_hp_frac(0.8);
    ui.set_story_hp_known(true);
    let equip: Vec<StorySlot> = [
        ("Head", Some("Ward-Circlet")),
        ("Amulet", Some("Salt Prism")),
        ("Chest", Some("Ashen Coat")),
        ("Cloak", Some("Dusk Mantle")),
        ("Hands", None),
        ("Legs", None),
        ("Feet", Some("Cinder Boots")),
        ("Main hand", Some("Lantern Staff")),
        ("Off hand", Some("Bell Sigil")),
        ("Ring I", Some("Brass Band")),
        ("Ring II", None),
    ]
    .iter()
    .map(|(label, val)| StorySlot {
        label: (*label).into(),
        value: val.unwrap_or("").into(),
        known: val.is_some(),
    })
    .collect();
    let appear: Vec<StorySlot> = [
        ("Height", Some("Tall")),
        ("Build", Some("Wiry")),
        ("Hair", Some("Silver-streaked")),
        ("Eyes", Some("Amber")),
        ("Skin", Some("Weathered")),
        ("Notable", Some("Lantern scar")),
    ]
    .iter()
    .map(|(label, val)| StorySlot {
        label: (*label).into(),
        value: val.unwrap_or("").into(),
        known: val.is_some(),
    })
    .collect();
    ui.set_story_equipment(ModelRc::from(Rc::new(VecModel::from(equip))));
    ui.set_story_appearance(ModelRc::from(Rc::new(VecModel::from(appear))));
    ui.set_story_equipped_count(8);
    ui.set_story_appearance_count(6);
    ui.set_story_page(opts.story_page);

    // Settings
    ui.set_settings_page(opts.settings_page);
    ui.set_net_view(0);
    ui.set_touch_sound_on(true);
    ui.set_tts_voice(0);
    ui.set_mesh_enabled(true);
    ui.set_wifi_intent(true);
    ui.set_node_id(42);
    ui.set_ota_status("up to date".into());
    ui.set_net_current("realm-roam-5g".into());
    ui.set_net_status(2);
    ui.set_net_scanning(false);
    let wifi_model = Rc::new(VecModel::from(vec![
        WifiNet { ssid: "realm-roam-5g".into(), bars: 4, secured: true },
        WifiNet { ssid: "realm-iot".into(), bars: 3, secured: true },
        WifiNet { ssid: "realm-guest".into(), bars: 3, secured: false },
        WifiNet { ssid: "Studio-2G4".into(), bars: 2, secured: true },
        WifiNet { ssid: "Workshop".into(), bars: 1, secured: true },
    ]));
    ui.set_wifi_nets(ModelRc::from(wifi_model.clone()));
    ui.set_volume_level(11);
    ui.set_volume_muted(false);
    ui.set_volume_frac(11.0 / 15.0);

    // Notification shade (4 fixed slots)
    let notif_model = Rc::new(VecModel::from(vec![
        NotifCard {
            source: 4,
            title: "Home Assistant".into(),
            body: "Living Room cooled to 70\u{00b0}F".into(),
            age: "2m".into(),
            present: true,
        },
        NotifCard {
            source: 3,
            title: "WiFi".into(),
            body: "Joined realm-roam-5g (-51 dBm)".into(),
            age: "9m".into(),
            present: true,
        },
        NotifCard {
            source: 1,
            title: "Battery".into(),
            body: "Charged to 87% \u{00b7} 4082 mV".into(),
            age: "24m".into(),
            present: true,
        },
        NotifCard {
            source: 2,
            title: "Mesh OTA".into(),
            body: "Peer mythic-throne is on v0.12.1".into(),
            age: "1h".into(),
            present: true,
        },
    ]));
    ui.set_notif_cards(ModelRc::from(notif_model.clone()));
    ui.set_notif_total(4);

    // App switcher
    let switcher_tiles = vec![
        LauncherTile {
            name: "Snake".into(),
            accent: color_hex(0x35e0b0),
            icon_id: 0,
            idx: 0,
            present: true,
        },
        LauncherTile {
            name: "Tetris".into(),
            accent: color_hex(0x00d0f0),
            icon_id: 3,
            idx: 3,
            present: true,
        },
        LauncherTile {
            name: "2048".into(),
            accent: color_hex(0xf0d000),
            icon_id: 2,
            idx: 2,
            present: true,
        },
    ];
    ui.set_switcher_tiles(ModelRc::from(Rc::new(VecModel::from(switcher_tiles))));
    ui.set_switcher_count(3);

    // Apply requested theme, page, overlay, and AOD
    ui.global::<Theme>().set_scheme(opts.theme.clamp(0, 3));
    ui.set_current_page(opts.page.clamp(0, 4));
    if let Some(ref overlay) = opts.overlay {
        if let Err(err) = open_overlay_by_name(ui, overlay) {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    }
    if opts.aod {
        ui.set_aod(true);
    }

    MockModels {
        climate: climate_model,
        notifs: notif_model,
        wifi_nets: wifi_model,
        hunt_target: Rc::new(Cell::new(0)),
        kb_buf: Rc::new(RefCell::new(String::new())),
        kb_plain: Rc::new(Cell::new(false)),
        cpu_fast: Rc::new(Cell::new(true)),
    }
}

// ---------------------------------------------------------------------------
// Interactive callback & keyboard wiring
// ---------------------------------------------------------------------------

fn show_toast(ui: &WatchShell, msg: impl Into<SharedString>, toast_timer: &Rc<Timer>) {
    ui.set_toast_text(msg.into());
    let weak = ui.as_weak();
    toast_timer.start(TimerMode::SingleShot, Duration::from_millis(2200), move || {
        if let Some(u) = weak.upgrade() {
            u.set_toast_text("".into());
        }
    });
}

fn wire_callbacks(ui: &WatchShell, models: &MockModels, toast_timer: &Rc<Timer>) {
    // Radios & quick toggles
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_wifi_tap(move || {
            if let Some(u) = w.upgrade() {
                let next = !u.get_wifi_on();
                u.set_wifi_on(next);
                u.set_wifi_intent(next);
                u.set_wifi_cell(if next { "assoc \u{00b7} 42 mA" } else { "off \u{00b7} 0 mA" }.into());
                show_toast(&u, if next { "WiFi on" } else { "WiFi off" }, &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_ble_tap(move || {
            if let Some(u) = w.upgrade() {
                let next = !u.get_ble_on();
                u.set_ble_on(next);
                u.set_ble_cell(if next { "adv \u{00b7} 12 mA" } else { "off \u{00b7} 0 mA" }.into());
                show_toast(&u, if next { "BLE on" } else { "BLE off" }, &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_mesh_tap(move || {
            if let Some(u) = w.upgrade() {
                if u.get_settings_open() {
                    let next = !u.get_mesh_enabled();
                    u.set_mesh_enabled(next);
                    u.set_mesh_peers(if next { 2 } else { 0 });
                    show_toast(&u, if next { "Mesh enabled" } else { "Mesh disabled" }, &t);
                } else {
                    u.set_current_page(4);
                }
            }
        });
    }
    {
        let w = ui.as_weak();
        let fast = models.cpu_fast.clone();
        let t = toast_timer.clone();
        ui.on_cpu_tap(move || {
            if let Some(u) = w.upgrade() {
                let next = !fast.get();
                fast.set(next);
                let label = if next { "160 MHz" } else { "80 MHz" };
                u.set_cpu_text(label.into());
                u.set_cpu_cell(if next { "160 MHz \u{00b7} 34 mA" } else { "80 MHz \u{00b7} 21 mA" }.into());
                show_toast(&u, format!("CPU {label}"), &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_gyro_tap(move || {
            if let Some(u) = w.upgrade() {
                let next = !u.get_gyro_on();
                u.set_gyro_on(next);
                u.set_imu_cell(if next { "active \u{00b7} 4 mA" } else { "sleep \u{00b7} 1 mA" }.into());
                show_toast(&u, if next { "Gyro tilt on" } else { "Gyro tilt off" }, &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_brightness_changed(move |f| {
            if let Some(u) = w.upgrade() {
                let pct = (f.clamp(0.0, 1.0) * 100.0).round() as i32;
                let ma = (pct as f32 * 0.35).round() as i32;
                u.set_display_cell(format!("{pct}% \u{00b7} {ma} mA").into());
                show_toast(&u, format!("Brightness {pct}%"), &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_reboot_tap(move || {
            if let Some(u) = w.upgrade() {
                u.set_power_menu_open(false);
                show_toast(&u, "Simulated reboot", &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_power_shutdown_tap(move || {
            if let Some(u) = w.upgrade() {
                u.set_power_menu_open(false);
                show_toast(&u, "Simulated shutdown", &t);
            }
        });
    }

    // Launcher app dispatch
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_launch_app(move |idx| {
            let Some(u) = w.upgrade() else { return };
            u.set_launcher_open(false);
            match idx {
                5 => u.set_settings_open(true),
                6 => u.set_wled_open(true),
                7 => u.set_hunt_open(true),
                8 => u.set_energy_open(true),
                9 => u.set_climate_open(true),
                10 => {
                    u.set_voice_mode(0);
                    u.set_ask_open(true);
                }
                11 => u.set_mic_open(true),
                12 => u.set_theme_open(true),
                13 => u.set_lights_open(true),
                14 => u.set_ping_open(true),
                15 => u.set_story_open(true),
                16 => {
                    u.set_voice_mode(1);
                    u.set_message_open(true);
                }
                _ => {
                    let name = APPS.get(idx as usize).map(|a| a.name).unwrap_or("App");
                    show_toast(&u, format!("{name} (hardware framebuffer app)"), &t);
                }
            }
        });
    }

    // Theme picker
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_theme_changed(move |n| {
            if let Some(u) = w.upgrade() {
                let s = n.clamp(0, 3);
                u.global::<Theme>().set_scheme(s);
                let label = ["Midnight", "Paper", "Amber", "Violet"][s as usize];
                show_toast(&u, format!("Theme: {label}"), &t);
            }
        });
    }

    // WLED
    {
        let w = ui.as_weak();
        ui.on_wled_emit(move |act| {
            if let Some(u) = w.upgrade() {
                let label = match act {
                    0 => "-> ON",
                    1 => "-> OFF",
                    2 => "-> PRESET 1",
                    3 => "-> PRESET 2",
                    4 => "-> PRESET 3",
                    5 => "-> PRESET 4",
                    6 => "-> DIM +",
                    7 => "-> DIM -",
                    8 => "-> NIGHT",
                    _ => "-> SENT",
                };
                u.set_wled_status(label.into());
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_wled_close(move || {
            if let Some(u) = w.upgrade() {
                u.set_wled_open(false);
            }
        });
    }

    // Hunt
    {
        let w = ui.as_weak();
        let idx = models.hunt_target.clone();
        ui.on_hunt_next(move || {
            if let Some(u) = w.upgrade() {
                let next = (idx.get() + 1) % 2;
                idx.set(next);
                if next == 0 {
                    u.set_hunt_seek("SEEK mythic-throne".into());
                    u.set_hunt_hero("WARMER".into());
                    u.set_hunt_arrow("\u{2191}".into());
                    u.set_hunt_bar(0.74);
                    u.set_hunt_rssi("-54 dBm".into());
                    u.set_hunt_bucket("NEAR".into());
                    u.set_hunt_hot(true);
                    u.set_hunt_warmer(true);
                    u.set_hunt_colder(false);
                } else {
                    u.set_hunt_seek("SEEK obsidian-beacon".into());
                    u.set_hunt_hero("COLDER".into());
                    u.set_hunt_arrow("\u{2193}".into());
                    u.set_hunt_bar(0.38);
                    u.set_hunt_rssi("-71 dBm".into());
                    u.set_hunt_bucket("ROOM".into());
                    u.set_hunt_hot(false);
                    u.set_hunt_warmer(false);
                    u.set_hunt_colder(true);
                }
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_hunt_close(move || {
            if let Some(u) = w.upgrade() {
                u.set_hunt_open(false);
            }
        });
    }

    // Energy
    {
        let w = ui.as_weak();
        ui.on_energy_close(move || {
            if let Some(u) = w.upgrade() {
                u.set_energy_open(false);
            }
        });
    }

    // Climate
    {
        let climate = models.climate.clone();
        ui.on_climate_set_temp(move |id, temp| {
            for i in 0..climate.row_count() {
                if let Some(mut card) = climate.row_data(i) {
                    if card.id == id {
                        card.setpoint = temp.clamp(card.min, card.max);
                        climate.set_row_data(i, card);
                        break;
                    }
                }
            }
        });
    }
    {
        let climate = models.climate.clone();
        ui.on_climate_set_mode(move |id, mode| {
            for i in 0..climate.row_count() {
                if let Some(mut card) = climate.row_data(i) {
                    if card.id == id {
                        card.mode = mode;
                        card.action = match mode {
                            1 => 1,
                            2 => 2,
                            _ => 0,
                        };
                        climate.set_row_data(i, card);
                        break;
                    }
                }
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_climate_closed(move || {
            if let Some(u) = w.upgrade() {
                u.set_climate_open(false);
                u.set_climate_selected(-1);
            }
        });
    }

    // Lights
    {
        let w = ui.as_weak();
        ui.on_lights_cmd(move |cmd| {
            if let Some(u) = w.upgrade() {
                let total = u.get_lights_total().max(1);
                let next = match cmd {
                    0 => {
                        if u.get_lights_on_count() > 0 { 0 } else { total }
                    }
                    1 => total,
                    _ => 0,
                };
                u.set_lights_on_count(next);
                u.set_lights_pending(0);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_lights_closed(move || {
            if let Some(u) = w.upgrade() {
                u.set_lights_open(false);
            }
        });
    }

    // Ping & Ping pulse
    {
        let w = ui.as_weak();
        ui.on_ping_send(move || {
            if let Some(u) = w.upgrade() {
                u.set_ping_state(2);
                u.set_ping_result("mythic-throne \u{00b7} 14 ms".into());
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_ping_pulse_tap(move || {
            if let Some(u) = w.upgrade() {
                u.set_ping_pulse_open(false);
                u.set_ping_pulse_lit(false);
            }
        });
    }

    // Voice PTT
    {
        let w = ui.as_weak();
        ui.on_voice_ptt_pressed(move || {
            if let Some(u) = w.upgrade() {
                u.set_voice_state(1);
                u.set_voice_level(0.75);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_voice_ptt_released(move || {
            if let Some(u) = w.upgrade() {
                u.set_voice_state(3);
                u.set_voice_level(0.2);
                if u.get_voice_mode() == 1 {
                    u.set_voice_transcript("Heading downstairs in two minutes.".into());
                    u.set_voice_answer("Delivered to mythic-throne".into());
                } else {
                    u.set_voice_transcript("What's the living room temperature?".into());
                    u.set_voice_answer("Living Room is 71\u{00b0}F, cooling to 70\u{00b0}F.".into());
                }
            }
        });
    }

    // Sound gain
    {
        let w = ui.as_weak();
        ui.on_mic_gain_down(move || {
            if let Some(u) = w.upgrade() {
                u.set_mic_gain_db((u.get_mic_gain_db() - 3).clamp(0, 18));
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_mic_gain_up(move || {
            if let Some(u) = w.upgrade() {
                u.set_mic_gain_db((u.get_mic_gain_db() + 3).clamp(0, 18));
            }
        });
    }

    // Story
    {
        let w = ui.as_weak();
        ui.on_story_nav(move |p| {
            if let Some(u) = w.upgrade() {
                u.set_story_page(p.clamp(0, 3));
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_story_pick(move |ch| {
            if let Some(u) = w.upgrade() {
                u.set_story_play_title(format!("Chapter {ch}").into());
                u.set_story_playing(true);
                u.set_story_paused(false);
                u.set_story_page(1);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_story_pause(move || {
            if let Some(u) = w.upgrade() {
                u.set_story_paused(true);
                u.set_story_playing(false);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_story_resume(move || {
            if let Some(u) = w.upgrade() {
                u.set_story_paused(false);
                u.set_story_playing(true);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_story_stop(move || {
            if let Some(u) = w.upgrade() {
                u.set_story_playing(false);
                u.set_story_paused(false);
                u.set_story_page(0);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_story_note(move || {
            if let Some(u) = w.upgrade() {
                u.set_story_open(false);
                u.set_voice_mode(2);
                u.set_ask_open(true);
            }
        });
    }

    // Settings & volume
    {
        let w = ui.as_weak();
        ui.on_touch_sound_tap(move || {
            if let Some(u) = w.upgrade() {
                u.set_touch_sound_on(!u.get_touch_sound_on());
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_tts_voice_changed(move |v| {
            if let Some(u) = w.upgrade() {
                u.set_tts_voice(v);
                const NAMES: [&str; 6] = ["Thalia", "Apollo", "Helena", "Orion", "Pandora", "Draco"];
                let name = NAMES.get(v as usize).copied().unwrap_or("Thalia");
                show_toast(&u, &format!("Voice: {name}"), &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_settings_ota_tap(move || {
            if let Some(u) = w.upgrade() {
                u.set_ota_status("checking...".into());
                show_toast(&u, "Simulator: already up to date", &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_net_open(move || {
            if let Some(u) = w.upgrade() {
                u.set_net_view(1);
            }
        });
    }
    {
        let w = ui.as_weak();
        let nets = models.wifi_nets.clone();
        let kb_buf = models.kb_buf.clone();
        ui.on_net_pick(move |idx| {
            let Some(u) = w.upgrade() else { return };
            if let Some(net) = nets.row_data(idx as usize) {
                if net.secured {
                    kb_buf.borrow_mut().clear();
                    u.set_kb_title("PASSWORD".into());
                    u.set_kb_context(net.ssid);
                    u.set_kb_text("".into());
                    u.set_net_view(2);
                } else {
                    u.set_net_current(net.ssid);
                    u.set_net_status(2);
                    u.set_net_view(0);
                }
            }
        });
    }
    {
        let w = ui.as_weak();
        let kb_buf = models.kb_buf.clone();
        ui.on_net_manual(move || {
            if let Some(u) = w.upgrade() {
                kb_buf.borrow_mut().clear();
                u.set_kb_title("NETWORK SSID".into());
                u.set_kb_context("hidden network".into());
                u.set_kb_text("".into());
                u.set_kb_plain(true);
                u.set_net_view(2);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_net_back(move || {
            if let Some(u) = w.upgrade() {
                let v = u.get_net_view();
                u.set_net_view((v - 1).max(0));
            }
        });
    }
    let format_kb = |buf: &str, plain: bool| -> SharedString {
        if plain {
            buf.into()
        } else {
            "\u{2022}".repeat(buf.chars().count()).into()
        }
    };
    {
        let w = ui.as_weak();
        let kb_buf = models.kb_buf.clone();
        let kb_plain = models.kb_plain.clone();
        ui.on_kb_key(move |k| {
            if let Some(u) = w.upgrade() {
                let mut b = kb_buf.borrow_mut();
                b.push_str(k.as_str());
                u.set_kb_text(format_kb(&b, kb_plain.get()));
            }
        });
    }
    {
        let w = ui.as_weak();
        let kb_buf = models.kb_buf.clone();
        let kb_plain = models.kb_plain.clone();
        ui.on_kb_bksp_down(move || {
            if let Some(u) = w.upgrade() {
                let mut b = kb_buf.borrow_mut();
                b.pop();
                u.set_kb_text(format_kb(&b, kb_plain.get()));
            }
        });
    }
    {
        let w = ui.as_weak();
        let kb_buf = models.kb_buf.clone();
        let kb_plain = models.kb_plain.clone();
        ui.on_kb_eye(move || {
            if let Some(u) = w.upgrade() {
                let next = !kb_plain.get();
                kb_plain.set(next);
                u.set_kb_plain(next);
                u.set_kb_text(format_kb(&kb_buf.borrow(), next));
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_kb_done(move || {
            if let Some(u) = w.upgrade() {
                let ctx = u.get_kb_context();
                if !ctx.is_empty() && ctx != "hidden network" {
                    u.set_net_current(ctx.clone());
                }
                u.set_net_status(2);
                u.set_net_view(0);
                show_toast(&u, format!("Connected to {ctx}"), &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        const ACTIONS: [&str; 6] = [
            "Volume +",
            "Volume \u{2212}",
            "Launcher",
            "Power menu",
            "Read aloud",
            "None",
        ];
        let next_action = |cur: &str| -> &'static str {
            let pos = ACTIONS.iter().position(|a| *a == cur).unwrap_or(0);
            ACTIONS[(pos + 1) % ACTIONS.len()]
        };
        ui.on_button_cycle(move |slot| {
            let Some(u) = w.upgrade() else { return };
            match slot {
                0 => u.set_boot_short_action(next_action(&u.get_boot_short_action()).into()),
                1 => u.set_boot_long_action(next_action(&u.get_boot_long_action()).into()),
                2 => u.set_pwron_short_action(next_action(&u.get_pwron_short_action()).into()),
                3 => u.set_pwron_long_action(next_action(&u.get_pwron_long_action()).into()),
                _ => {}
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_volume_down(move || {
            if let Some(u) = w.upgrade() {
                let lvl = (u.get_volume_level() - 1).clamp(0, 15);
                u.set_volume_level(lvl);
                u.set_volume_muted(false);
                u.set_volume_frac(lvl as f32 / 15.0);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_volume_up(move || {
            if let Some(u) = w.upgrade() {
                let lvl = (u.get_volume_level() + 1).clamp(0, 15);
                u.set_volume_level(lvl);
                u.set_volume_muted(false);
                u.set_volume_frac(lvl as f32 / 15.0);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_volume_mute_tap(move || {
            if let Some(u) = w.upgrade() {
                u.set_volume_muted(!u.get_volume_muted());
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_volume_changed(move |f| {
            if let Some(u) = w.upgrade() {
                let lvl = (f.clamp(0.0, 1.0) * 15.0).round() as i32;
                u.set_volume_level(lvl);
                u.set_volume_muted(false);
            }
        });
    }

    // Switcher & Notification shade
    {
        let w = ui.as_weak();
        ui.on_open_switcher(move || {
            if let Some(u) = w.upgrade() {
                u.set_switcher_open(true);
            }
        });
    }
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.on_switcher_resume(move |idx| {
            if let Some(u) = w.upgrade() {
                let name = APPS.get(idx as usize).map(|a| a.name).unwrap_or("App");
                show_toast(&u, format!("Resumed {name}"), &t);
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_open_shade(move || {
            if let Some(u) = w.upgrade() {
                u.set_notif_unread(0);
                u.set_shade_open(true);
            }
        });
    }
    {
        let w = ui.as_weak();
        let notifs = models.notifs.clone();
        ui.on_notif_dismiss(move |slot| {
            let Some(u) = w.upgrade() else { return };
            let idx = slot as usize;
            let mut active: Vec<NotifCard> = (0..notifs.row_count())
                .filter_map(|i| notifs.row_data(i))
                .filter(|c| c.present)
                .collect();
            if idx < active.len() {
                active.remove(idx);
            }
            let total = active.len() as i32;
            for i in 0..4 {
                let card = active.get(i).cloned().unwrap_or(NotifCard {
                    source: 0,
                    title: "".into(),
                    body: "".into(),
                    age: "".into(),
                    present: false,
                });
                notifs.set_row_data(i, card);
            }
            u.set_notif_total(total);
        });
    }
    {
        let w = ui.as_weak();
        let notifs = models.notifs.clone();
        ui.on_notif_clear(move || {
            let Some(u) = w.upgrade() else { return };
            for i in 0..4 {
                notifs.set_row_data(
                    i,
                    NotifCard {
                        source: 0,
                        title: "".into(),
                        body: "".into(),
                        age: "".into(),
                        present: false,
                    },
                );
            }
            u.set_notif_total(0);
            u.set_notif_unread(0);
        });
    }

    // Keyboard shortcuts (via winit window events — zero edits to ui/*.slint)
    {
        let w = ui.as_weak();
        let t = toast_timer.clone();
        ui.window().on_winit_window_event(move |_win, event| {
            let WinitWindowEvent::KeyboardInput { event: key_ev, .. } = event else {
                return EventResult::Propagate;
            };
            if key_ev.state != ElementState::Pressed {
                return EventResult::Propagate;
            }
            let Some(u) = w.upgrade() else {
                return EventResult::Propagate;
            };
            match &key_ev.logical_key {
                Key::Named(NamedKey::ArrowLeft) => {
                    if u.get_launcher_open() {
                        let pc = u.get_launcher_page_count().max(1);
                        u.set_launcher_page((u.get_launcher_page() + pc - 1) % pc);
                    } else if u.get_settings_open() {
                        u.set_settings_page((u.get_settings_page() + 6) % 7);
                    } else if u.get_story_open() {
                        u.set_story_page((u.get_story_page() + 3) % 4);
                    } else {
                        u.set_current_page((u.get_current_page() + 4) % 5);
                    }
                    EventResult::PreventDefault
                }
                Key::Named(NamedKey::ArrowRight) => {
                    if u.get_launcher_open() {
                        let pc = u.get_launcher_page_count().max(1);
                        u.set_launcher_page((u.get_launcher_page() + 1) % pc);
                    } else if u.get_settings_open() {
                        u.set_settings_page((u.get_settings_page() + 1) % 7);
                    } else if u.get_story_open() {
                        u.set_story_page((u.get_story_page() + 1) % 4);
                    } else {
                        u.set_current_page((u.get_current_page() + 1) % 5);
                    }
                    EventResult::PreventDefault
                }
                Key::Named(NamedKey::ArrowUp) => {
                    if u.get_launcher_open() {
                        let pc = u.get_launcher_page_count().max(1);
                        u.set_launcher_page((u.get_launcher_page() + pc - 1) % pc);
                    } else if u.get_settings_open() {
                        u.set_settings_page((u.get_settings_page() + 6) % 7);
                    }
                    EventResult::PreventDefault
                }
                Key::Named(NamedKey::ArrowDown) => {
                    if u.get_launcher_open() {
                        let pc = u.get_launcher_page_count().max(1);
                        u.set_launcher_page((u.get_launcher_page() + 1) % pc);
                    } else if u.get_settings_open() {
                        u.set_settings_page((u.get_settings_page() + 1) % 7);
                    }
                    EventResult::PreventDefault
                }
                Key::Named(NamedKey::Escape) => {
                    close_all_overlays(&u);
                    EventResult::PreventDefault
                }
                Key::Character(ch) => match ch.as_str() {
                    "1" | "2" | "3" | "4" | "5" => {
                        let p = (ch.as_bytes()[0] - b'1') as i32;
                        close_all_overlays(&u);
                        u.set_current_page(p);
                        EventResult::PreventDefault
                    }
                    "l" | "L" => {
                        let open = !u.get_launcher_open();
                        close_all_overlays(&u);
                        u.set_launcher_open(open);
                        EventResult::PreventDefault
                    }
                    "s" | "S" => {
                        let open = !u.get_settings_open();
                        close_all_overlays(&u);
                        u.set_settings_open(open);
                        EventResult::PreventDefault
                    }
                    "n" | "N" => {
                        let open = !u.get_shade_open();
                        close_all_overlays(&u);
                        u.set_shade_open(open);
                        EventResult::PreventDefault
                    }
                    "t" | "T" => {
                        let open = !u.get_theme_open();
                        close_all_overlays(&u);
                        u.set_theme_open(open);
                        EventResult::PreventDefault
                    }
                    "[" | "]" => {
                        let cur = u.global::<Theme>().get_scheme();
                        let next = if ch.as_str() == "]" {
                            (cur + 1) % 4
                        } else {
                            (cur + 3) % 4
                        };
                        u.global::<Theme>().set_scheme(next);
                        let label = ["Midnight", "Paper", "Amber", "Violet"][next as usize];
                        show_toast(&u, format!("Theme: {label}"), &t);
                        EventResult::PreventDefault
                    }
                    "a" | "A" => {
                        let next = !u.get_aod();
                        u.set_aod(next);
                        EventResult::PreventDefault
                    }
                    "v" | "V" => {
                        let next = !u.get_volume_overlay_open();
                        u.set_volume_overlay_open(next);
                        EventResult::PreventDefault
                    }
                    "p" | "P" => {
                        let next = !u.get_power_menu_open();
                        u.set_power_menu_open(next);
                        EventResult::PreventDefault
                    }
                    _ => EventResult::Propagate,
                },
                _ => EventResult::Propagate,
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Entrypoint
// ---------------------------------------------------------------------------

fn run_headless_screenshot(opts: &CliOpts, out_path: &PathBuf, utc_offset_secs: i64) {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(slint::PhysicalSize::new(SCREEN_W as u32, SCREEN_H as u32));
    let clock = Rc::new(Cell::new(Duration::ZERO));

    slint::platform::set_platform(Box::new(HeadlessPlatform {
        window: window.clone(),
        clock: clock.clone(),
    }))
    .expect("failed to install headless Slint platform");

    let ui = WatchShell::new().expect("failed to create WatchShell");
    let _models = populate_mock_state(&ui, opts, utc_offset_secs);
    ui.show().expect("failed to show headless window");

    // Advance the virtual animation clock past all transition durations (260ms
    // page carousel slide, 480ms hint fade, etc.) with zero wall-clock sleep.
    slint::platform::update_timers_and_animations();
    clock.set(Duration::from_millis(1000));
    slint::platform::update_timers_and_animations();

    let mut frame = Rgb8Buffer {
        pixels: vec![Rgb8Pixel::new(0, 0, 0); SCREEN_W * SCREEN_H],
        width: SCREEN_W,
    };
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render_by_line(&mut frame);
    });

    if let Err(err) = write_png(out_path, SCREEN_W as u32, SCREEN_H as u32, &frame.pixels) {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
    println!(
        "wrote {} ({}x{})",
        out_path.display(),
        SCREEN_W,
        SCREEN_H
    );
}

fn run_interactive(opts: &CliOpts, utc_offset_secs: i64) {
    let ui = WatchShell::new().expect("failed to create WatchShell");
    let models = populate_mock_state(&ui, opts, utc_offset_secs);
    let toast_timer = Rc::new(Timer::default());
    wire_callbacks(&ui, &models, &toast_timer);

    // Set a descriptive native desktop window title once winit creates it.
    let weak_title = ui.as_weak();
    let _ = slint::spawn_local(async move {
        if let Some(u) = weak_title.upgrade() {
            if let Ok(win) = u.window().winit_window().await {
                let title = if cfg!(feature = "cyd") {
                    "CYD Watch Simulator (320x240)"
                } else {
                    "ESP32-C6 Watch Simulator (410x502)"
                };
                win.set_title(title);
            }
        }
    });

    // Tick the clock every 250ms when time isn't pinned with --time.
    let _clock_timer = if opts.time_override.is_none() {
        let timer = Timer::default();
        let weak = ui.as_weak();
        timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
            if let Some(u) = weak.upgrade() {
                let (h, m, s, date) = current_local_clock(utc_offset_secs);
                apply_clock(&u, h, m, s, &date);
            }
        });
        Some(timer)
    } else {
        None
    };

    ui.run().expect("Slint event loop failed");
}

fn main() {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let utc_offset_secs = detect_utc_offset_secs();

    if let Some(ref out_path) = opts.screenshot {
        run_headless_screenshot(&opts, out_path, utc_offset_secs);
    } else {
        run_interactive(&opts, utc_offset_secs);
    }
}
