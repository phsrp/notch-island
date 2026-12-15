//! Notch Island: a tiny notch that hides until hovered, then opens into a
//! media / calendar / weather / hardware dashboard.

#![windows_subsystem = "windows"]

mod config;
mod gfx;
mod services;
mod switcher;
mod ui;
mod update;

use std::cell::RefCell;
use std::sync::mpsc::{channel, Sender};
use std::time::{Duration, Instant};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;

use gfx::{rect, Align, Art, Color, Gfx, Rect};
use services::{MediaCmd, State};
use ui::{Action, View, VIEWS};

// Dock measurements taken from Hitodama's island at 100% scaling.
const CANVAS_W: f32 = 439.0;
const CANVAS_H: f32 = 210.0;
const DOCK_W: f32 = 179.0;
const DOCK_H: f32 = 27.0;
/// The slim bar the island rests as when the dock is switched off.
const COMPACT_W: f32 = 134.0;
const COMPACT_H: f32 = 8.0;
const PEEK_W: f32 = 185.0;
const PEEK_H: f32 = 28.0;
const FLARE: f32 = 12.0;
const RADIUS: f32 = 13.0;
const PANEL_FLARE: f32 = 18.0;
const PANEL_RADIUS: f32 = 22.0;
/// How long a paused track stays on the resting dock.
const PAUSED_LINGER: Duration = Duration::from_secs(300);
const DOCK_BLACK: u32 = 0x030303;
const PEEK_GROW: f32 = 0.20;
const PEEK_SHRINK: f32 = 0.18;
const FADE_IN: f32 = 0.14;
const FADE_OUT: f32 = 0.09;
const PEEK_DELAY: Duration = Duration::from_millis(60);
const CLOSE_DELAY: Duration = Duration::from_millis(350);
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("NotchIsland");

#[derive(Clone, Copy, PartialEq)]
enum Popup {
    Volume,
    Song,
}

/// A damped spring, using the Windhawk mod's integration and constants.
#[derive(Clone, Copy)]
struct Spring {
    value: f32,
    velocity: f32,
}

impl Spring {
    fn at(value: f32) -> Spring {
        Spring { value, velocity: 0.0 }
    }

    fn step(&mut self, target: f32, dt: f32, stiffness: f32, damping: f32, epsilon: f32) -> bool {
        let mut left = dt;
        while left > 0.0 {
            let h = left.min(0.001);
            self.velocity += (stiffness * (target - self.value) - damping * self.velocity) * h;
            self.value += self.velocity * h;
            left -= h;
        }
        let settled = (target - self.value).abs() < epsilon && self.velocity.abs() < epsilon * 12.0;
        if settled {
            self.value = target;
            self.velocity = 0.0;
        }
        !settled
    }

    /// The mod grows quickly and settles back more gently.
    fn resize(&mut self, target: f32, dt: f32) -> bool {
        let (stiffness, damping) = if target > self.value { (380.0, 26.0) } else { (200.0, 28.0) };
        self.step(target, dt, stiffness, damping, 0.3)
    }
}

fn smooth(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// Moves `value` towards `target`, taking `seconds` to cross from 0 to 1.
fn approach(value: &mut f32, target: f32, dt: f32, seconds: f32) -> bool {
    if *value == target {
        return false;
    }
    let step = dt / seconds;
    *value += (target - *value).clamp(-step, step);
    true
}

struct App {
    gfx: Gfx,
    state: State,
    media: Sender<MediaCmd>,
    cfg: config::Config,
    origin: POINT,
    width: Spring,
    height: Spring,
    open: bool,
    peek: bool,
    peek_t: f32,
    media_alpha: f32,
    media_t: f32,
    last_played: Option<Instant>,
    wave: f32,
    morphing: bool,
    tab: Spring,
    click_through: bool,
    view: View,
    view_chosen: bool,
    hover_since: Option<Instant>,
    left_since: Option<Instant>,
    popup: Option<(Popup, Instant)>,
    seen_volume: u64,
    seen_song: String,
    art: Option<Art>,
    art_id: u64,
    bars: [f32; 7],
    hits: ui::Hits,
    month_offset: i32,
    seeking: Option<Rect>,
    switcher: switcher::Switcher,
    /// Set by the "+N" slot; the menu opens once the app is no longer borrowed.
    list_sources: bool,
    menu_open: bool,
    hidden: bool,
    screen_checked: Instant,
    last_tick: Instant,
    last_paint: Instant,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|cell| cell.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn main() -> Result<()> {
    unsafe {
        // A second copy would just draw on top of the first.
        // After an update the old process may still be shutting down.
        let relaunch = std::env::args().any(|a| a == "--relaunch");
        let mut tries = 0;
        let _mutex = loop {
            let handle = CreateMutexW(None, true, w!("Local\\NotchIslandSingleInstance"))?;
            if GetLastError() != ERROR_ALREADY_EXISTS {
                break handle;
            }
            let _ = CloseHandle(handle);
            tries += 1;
            if !relaunch || tries > 50 {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        update::cleanup();
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: w!("NotchIsland"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            class.lpszClassName,
            w!("Notch Island"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            instance,
            None,
        )?;

        let scale = GetDpiForSystem() as f32 / 96.0;
        let gfx = Gfx::new(CANVAS_W, CANVAS_H, scale)?;
        let origin = POINT { x: (GetSystemMetrics(SM_CXSCREEN) - gfx.width) / 2, y: 0 };
        let cfg = config::load();
        update::AUTO.store(cfg.auto_update, std::sync::atomic::Ordering::Relaxed);
        let rests_as_dock = cfg.show_notch;
        let state: State = Default::default();
        state.lock().unwrap().weather_location = cfg.weather_location.clone();
        let (tx, rx) = channel();
        services::spawn(state.clone(), rx);
        APP.with(|a| {
            *a.borrow_mut() = Some(App {
                gfx,
                state,
                media: tx,
                cfg,
                origin,
                width: Spring::at(if rests_as_dock { DOCK_W } else { COMPACT_W }),
                height: Spring::at(if rests_as_dock { DOCK_H } else { COMPACT_H }),
                open: false,
                peek: false,
                peek_t: 0.0,
                media_alpha: 0.0,
                media_t: 0.0,
                last_played: None,
                wave: 0.0,
                morphing: false,
                tab: Spring::at(0.0),
                click_through: true,
                view: View::Media,
                view_chosen: false,
                hover_since: None,
                left_since: None,
                popup: None,
                seen_volume: 0,
                seen_song: String::new(),
                art: None,
                art_id: 0,
                bars: [0.0; 7],
                hits: Vec::new(),
                month_offset: 0,
                seeking: None,
                switcher: switcher::Switcher::new(),
                list_sources: false,
                menu_open: false,
                hidden: false,
                screen_checked: Instant::now(),
                last_tick: Instant::now(),
                last_paint: Instant::now() - Duration::from_secs(1),
            })
        });
        let args: Vec<String> = std::env::args().collect();
        if args.get(1).map(String::as_str) == Some("--snapshot") {
            let dir = std::path::PathBuf::from(args.get(2).map_or(".", String::as_str));
            if let Some(theme) = args.get(3).and_then(|v| v.parse().ok()) {
                with_app(|a| a.cfg.theme = theme);
            }
            // Give the media, stats and weather workers time to report.
            std::thread::sleep(Duration::from_secs(6));
            with_app(|a| a.snapshot(hwnd, &dir));
            return Ok(());
        }
        let target = hwnd.0 as isize;
        update::spawn_auto(move || {
            let _ = PostMessageW(HWND(target as *mut _), WM_UPDATED, WPARAM(0), LPARAM(0));
        });
        with_app(|a| a.paint(hwnd));
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, 1, 15, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

impl App {
    fn panel(&self) -> Rect {
        let w = self.width.value;
        rect((CANVAS_W - w) / 2.0, 0.0, w, self.height.value.max(1.0))
    }

    fn cursor(&self) -> (f32, f32) {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        ((p.x - self.origin.x) as f32 / self.gfx.scale, (p.y - self.origin.y) as f32 / self.gfx.scale)
    }

    /// Where the resting dock springs to: the hovered size, or its rest size.
    fn dock_target(&self, peeking: bool, carrying: bool) -> (f32, f32) {
        let grow = peeking || (self.cfg.show_notch && carrying);
        match (grow, self.cfg.show_notch) {
            (true, _) => (PEEK_W, PEEK_H),
            (false, true) => (DOCK_W, DOCK_H),
            (false, false) => (COMPACT_W, COMPACT_H),
        }
    }

    fn dock_size(&self) -> (f32, f32) {
        // With the dock on, a track widens it to the hovered size. With it off
        // the island stays an ultra-small bar until the mouse arrives.
        let (rest_w, rest_h, grow) = if self.cfg.show_notch {
            (DOCK_W, DOCK_H, self.peek_t.max(self.media_t))
        } else {
            (COMPACT_W, COMPACT_H, self.peek_t)
        };
        let u = ease_out(grow);
        (rest_w + (PEEK_W - rest_w) * u, rest_h + (PEEK_H - rest_h) * u)
    }

    fn tick(&mut self, hwnd: HWND) {
        let now = Instant::now();
        let dt = (now - self.last_tick).as_secs_f32().min(0.05);
        self.last_tick = now;

        // Walking the window list is too much for every 15 ms frame.
        if now - self.screen_checked >= Duration::from_millis(200) {
            self.screen_checked = now;
            let fullscreen = self.cfg.hide_on_fullscreen && fullscreen_app(hwnd);
            if fullscreen != self.hidden {
                self.hidden = fullscreen;
                unsafe {
                    let _ = ShowWindow(hwnd, if fullscreen { SW_HIDE } else { SW_SHOWNOACTIVATE });
                }
            }
        }
        if self.hidden {
            self.state.lock().unwrap().want_bands = false;
            return;
        }

        // Hover is polled so it works while the window is click-through.
        let (x, y) = self.cursor();
        let panel = self.panel();
        let zone = if self.open {
            rect(panel.x - 6.0, 0.0, panel.w + 12.0, panel.h + 8.0)
        } else {
            rect(panel.x, 0.0, panel.w, panel.h.max(3.0))
        };
        let inside = zone.contains(x, y);
        if inside {
            self.left_since = None;
            let since = *self.hover_since.get_or_insert(now);
            // A held mouse button means a drag is passing by, not a visit.
            if !self.open && !self.peek && now - since >= PEEK_DELAY && !mouse_down() {
                self.peek = true;
                // Other top-of-screen overlays may have climbed above us.
                unsafe {
                    let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
            }
        } else {
            self.hover_since = None;
            self.peek = false;
            if self.open && !self.cfg.pinned && !self.menu_open && self.seeking.is_none() {
                let since = *self.left_since.get_or_insert(now);
                if now - since >= CLOSE_DELAY {
                    self.open = false;
                    self.view_chosen = false;
                    self.month_offset = 0;
                }
            }
        }
        if self.cfg.pinned && !self.open {
            self.open_panel();
        }
        // Only the shape itself takes the mouse; the shadow and the empty
        // canvas around it let clicks through to whatever is underneath.
        let through = !(inside || self.menu_open || self.seeking.is_some());
        if through != self.click_through {
            self.click_through = through;
            unsafe {
                let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let bit = WS_EX_TRANSPARENT.0 as isize;
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, if through { style | bit } else { style & !bit });
            }
        }

        let (revision, song, playing, art_id, art, bands) = {
            let s = self.state.lock().unwrap();
            (
                s.audio.revision,
                if s.media.active { s.media.title.clone() } else { String::new() },
                s.media.playing,
                s.media.art_id,
                s.media.art.clone(),
                s.audio.bands,
            )
        };
        if revision != self.seen_volume {
            self.seen_volume = revision;
            if self.cfg.volume_popup {
                self.popup = Some((Popup::Volume, now));
            }
        }
        if song != self.seen_song {
            self.seen_song = song.clone();
            if self.cfg.song_popup && !song.is_empty() {
                self.popup = Some((Popup::Song, now));
            }
        }
        if let Some((kind, at)) = self.popup {
            let life = if kind == Popup::Volume { 1.4 } else { 3.0 };
            if now - at > Duration::from_secs_f32(life) {
                self.popup = None;
            }
        }
        if art_id != self.art_id {
            self.art_id = art_id;
            self.art = art.and_then(|bytes| self.gfx.load_art(&bytes).ok());
        }

        let media_active = !song.is_empty();
        let peeking = self.peek && !self.open;
        let tween = if peeking {
            approach(&mut self.peek_t, 1.0, dt, PEEK_GROW)
        } else {
            approach(&mut self.peek_t, 0.0, dt, PEEK_SHRINK)
        };
        if playing {
            self.last_played = Some(now);
            self.wave = (self.wave + dt * 5.0) % std::f32::consts::TAU;
        }
        // Album art and bars stay while a track plays or was paused recently,
        // and always show on hover.
        let recent = self.last_played.is_some_and(|at| now - at < PAUSED_LINGER);
        let carrying = media_active && (playing || recent);
        let widening = if carrying {
            approach(&mut self.media_t, 1.0, dt, PEEK_GROW)
        } else {
            approach(&mut self.media_t, 0.0, dt, PEEK_SHRINK)
        };
        let wanted = media_active && !self.open && (carrying || peeking);
        let fading = approach(
            &mut self.media_alpha,
            if wanted { 1.0 } else { 0.0 },
            dt,
            if wanted { FADE_IN } else { FADE_OUT },
        ) || widening;

        let bars_visible = playing && (self.media_alpha > 0.0 || (self.open && self.view == View::Media));
        self.state.lock().unwrap().want_bands = bars_visible;
        for (bar, target) in self.bars.iter_mut().zip(bands) {
            let speed = if target > *bar { 25.0 } else { 9.0 };
            *bar += (target - *bar) * (speed * dt).min(1.0);
        }

        let mut resizing = false;
        // The dock grows and settles on the same springs as the open panel, so
        // closing from a hover feels like closing from the big panel.
        let (tw, th) = if self.open {
            (ui::PANEL_W, ui::PANEL_H)
        } else if self.popup.is_some() {
            (270.0, 38.0)
        } else {
            self.dock_target(peeking, carrying)
        };
        if self.open || self.popup.is_some() || self.width.value != tw || self.height.value != th {
            self.morphing = true;
        }
        if self.morphing {
            let w = self.width.resize(tw, dt);
            let h = self.height.resize(th, dt);
            resizing = w || h;
            self.morphing = resizing || self.open || self.popup.is_some();
        }

        // View switching: the mod's tab spring, with hard stops at both ends.
        let index = self.index() as f32;
        let mut sliding = false;
        if self.tab.value != index || self.tab.velocity != 0.0 {
            sliding = self.tab.step(index, dt, 250.0, 31.0, 0.001);
            let last = (VIEWS.len() - 1) as f32;
            if self.tab.value < 0.0 || self.tab.value > last {
                self.tab = Spring::at(self.tab.value.clamp(0.0, last));
            }
        }

        let hovered = self.hits.iter().find(|(r, _)| inside && r.contains(x, y)).and_then(|(_, a)| match a {
            Action::Source(_, slot) | Action::MoreSources(slot) => Some(*slot),
            _ => None,
        });
        let (switching, request) = {
            let shared = self.state.lock().unwrap();
            self.switcher.step(&shared.media, hovered, mouse_down(), dt)
        };
        if let Some(id) = request {
            let _ = self.media.send(MediaCmd::Select(id));
        }

        let idle_for = now - self.last_paint;
        let due = tween
            || fading
            || resizing
            || sliding
            || (switching && self.open)
            || (bars_visible && idle_for >= Duration::from_millis(30))
            || ((self.open || self.popup.is_some()) && idle_for >= Duration::from_millis(100))
            || idle_for >= Duration::from_millis(1000);
        if due {
            self.paint(hwnd);
        }
    }

    fn index(&self) -> usize {
        VIEWS.iter().position(|v| *v == self.view).unwrap_or(0)
    }

    fn snapshot(&mut self, hwnd: HWND, dir: &std::path::Path) {
        // One tick picks up the album art from the media worker.
        self.tick(hwnd);
        self.hidden = false;
        let shots = [
            ("dock", None, 0.0, 0.0),
            ("peek", None, 1.0, 1.0),
            ("media", Some(View::Media), 0.0, 0.0),
            ("calendar", Some(View::Calendar), 0.0, 0.0),
            ("weather", Some(View::Weather), 0.0, 0.0),
            ("system", Some(View::System), 0.0, 0.0),
        ];
        for (name, view, peek, alpha) in shots {
            self.open = view.is_some();
            self.popup = None;
            self.view = view.unwrap_or(View::Media);
            self.tab = Spring::at(self.index() as f32);
            self.peek_t = peek;
            self.media_alpha = alpha;
            self.media_t = peek;
            self.bars = [0.0; 7];
            let (w, h) = if self.open { (ui::PANEL_W, ui::PANEL_H) } else { self.dock_size() };
            self.width = Spring::at(w);
            self.height = Spring::at(h);
            self.compose();
            let _ = self.gfx.save_bmp(&dir.join(format!("{name}.bmp")));
        }
    }

    fn open_panel(&mut self) {
        self.open = true;
        self.peek = false;
        self.popup = None;
        self.left_since = None;
        if !self.view_chosen {
            self.view = if self.state.lock().unwrap().media.active { View::Media } else { View::Calendar };
            self.tab = Spring::at(self.index() as f32);
        }
    }

    fn paint(&mut self, hwnd: HWND) {
        self.compose();
        self.gfx.present(hwnd, self.origin.x, self.origin.y);
    }

    fn compose(&mut self) {
        self.last_paint = Instant::now();
        let panel = self.panel();
        let theme = &config::THEMES[self.cfg.theme % config::THEMES.len()];
        let current = self.index();
        let shared = self.state.lock().unwrap();
        let g = &mut self.gfx;
        g.begin();
        self.hits.clear();
        let grown = ((panel.h - PEEK_H) / (ui::PANEL_H - PEEK_H)).clamp(0.0, 1.0);
        let radius = RADIUS + (PANEL_RADIUS - RADIUS) * smooth(grown);
        let flare = FLARE + (PANEL_FLARE - FLARE) * smooth(grown);
        if panel.h <= 2.0 {
            g.notch(panel, 0.0, 0.0, Color(DOCK_BLACK, 0.01));
        } else {
            // A soft drop shadow built from faint, slightly larger copies.
            let strength = (panel.h / DOCK_H).min(1.0);
            for i in 1..=9 {
                let i = i as f32;
                let shade = rect(panel.x - i * 0.6, 0.0, panel.w + i * 1.2, panel.h + i);
                g.notch(shade, flare, radius + i * 0.6, Color(0, 0.022 * strength));
            }
            g.notch(panel, flare, radius, Color(theme.bg, 1.0));
            // The open panel's backdrop warms from the theme towards the artwork's colour.
            let weight = smooth((panel.h - 40.0) / 90.0);
            if weight > 0.01 && shared.media.active {
                let tint = ui::pastel(self.art.as_ref().and_then(|a| a.accent).unwrap_or(theme.accent));
                let stops = [
                    (0.0, ui::blend(theme.bg, tint, 0.02)),
                    (0.45, ui::blend(theme.bg, tint, 0.09)),
                    (1.0, ui::blend(theme.bg, tint, if ui::is_light(theme) { 0.22 } else { 0.27 })),
                ];
                g.notch_gradient(panel, flare, radius, &stops, weight);
            }
        }
        let ctx = ui::Ctx {
            shared: &shared,
            cfg: &self.cfg,
            theme,
            art: self.art.as_ref(),
            month_offset: self.month_offset,
            bars: &self.bars,
            wave: self.wave,
            switcher: &self.switcher,
        };
        let content = smooth((panel.h - 56.0) / 64.0);
        if let Some((kind, _)) = self.popup.filter(|_| !self.open) {
            if panel.h > 24.0 {
                g.clip(panel);
                popup(g, &ctx, kind, panel);
                g.unclip();
            }
        } else if content > 0.01 {
            g.clip(panel);
            let full = rect((CANVAS_W - ui::PANEL_W) / 2.0, 0.0, ui::PANEL_W, ui::PANEL_H);
            let position = self.tab.value;
            let mut scratch = Vec::new();
            for (i, view) in VIEWS.iter().enumerate() {
                let away = i as f32 - position;
                if away.abs() >= 1.0 {
                    continue;
                }
                let eased = smooth(away.abs());
                g.set_view(full.x + full.w / 2.0, full.h / 2.0, 1.0 - 0.035 * eased, away * 34.0);
                g.fade = content * (1.0 - eased).powf(1.4);
                // Only the destination view takes clicks.
                let hits = if i == current && self.open { &mut self.hits } else { &mut scratch };
                ui::draw_view(g, &ctx, *view, full, hits);
            }
            g.set_view(0.0, 0.0, 1.0, 0.0);
            g.fade = content;
            let hits = if self.open { &mut self.hits } else { &mut scratch };
            ui::draw_chrome(g, &ctx, position, full, hits);
            g.fade = 1.0;
            g.unclip();
        }
        if !self.open && self.popup.is_none() && panel.h > 12.0 && panel.h < 57.0 {
            g.fade = 1.0 - smooth((panel.h - PEEK_H) / 29.0);
            dock_face(g, &ctx, panel, self.media_alpha);
            g.fade = 1.0;
        }
    }

    fn click(&mut self, hwnd: HWND, x: f32, y: f32) {
        if !self.open {
            self.open_panel();
            return;
        }
        let Some((area, action)) = self.hits.iter().rev().find(|(r, _)| r.contains(x, y)).copied() else {
            return;
        };
        match action {
            Action::Show(v) => self.set_view(v),
            Action::PlayPause => {
                let _ = self.media.send(MediaCmd::PlayPause);
            }
            Action::Next => {
                let _ = self.media.send(MediaCmd::Next);
            }
            Action::Prev => {
                let _ = self.media.send(MediaCmd::Prev);
            }
            Action::Pin => {
                self.cfg.pinned = !self.cfg.pinned;
                config::save(&self.cfg);
            }
            Action::Source(index, _) => self.pick_source(index),
            Action::MoreSources(_) => self.list_sources = true,
            Action::Seek => {
                self.seeking = Some(area);
                unsafe {
                    SetCapture(hwnd);
                }
            }
            Action::Month(d) => self.month_offset += d,
            Action::ThisMonth => self.month_offset = 0,
        }
        self.paint(hwnd);
    }

    fn pick_source(&mut self, index: usize) {
        let media = self.state.lock().unwrap().media.clone();
        if let Some(id) = self.switcher.pick(&media, index) {
            let _ = self.media.send(MediaCmd::Select(id));
        }
    }

    fn release(&mut self, x: f32) {
        if let Some(bar) = self.seeking.take() {
            let duration = self.state.lock().unwrap().media.duration;
            let at = ((x - bar.x) / bar.w).clamp(0.0, 1.0) as f64 * duration;
            let _ = self.media.send(MediaCmd::Seek(at));
            unsafe {
                let _ = ReleaseCapture();
            }
        }
    }

    fn set_view(&mut self, view: View) {
        self.view = view;
        self.view_chosen = true;
    }

    fn wheel(&mut self, hwnd: HWND, down: bool) {
        if !self.open {
            // Scrolling down on the dock opens the panel.
            if down {
                self.open_panel();
            }
            return;
        }
        let i = self.index();
        let next = if down { (i + 1).min(VIEWS.len() - 1) } else { i.saturating_sub(1) };
        self.set_view(VIEWS[next]);
        self.paint(hwnd);
    }
}

fn dock_face(g: &mut Gfx, ctx: &ui::Ctx, panel: Rect, media_alpha: f32) {
    let now = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let time = if ctx.cfg.clock_24h {
        format!("{:02}:{:02}", now.wHour, now.wMinute)
    } else {
        let hour = match now.wHour % 12 { 0 => 12, h => h };
        format!("{}:{:02}", hour, now.wMinute)
    };
    let h = panel.h.min(PEEK_H);
    g.dock_time(&time, rect(panel.x, 0.4, panel.w, h - 0.5), Color(ctx.theme.fg, 0.95));
    if media_alpha > 0.0 {
        let base = g.fade;
        g.fade = base * media_alpha;
        let accent = ui::accent(ctx);
        // Bars on the left, album art on the right, about 11 px in.
        ui::dock_bars(g, ctx.bars, panel.x + 10.3, h / 2.0 + 0.2, accent);
        let art = rect(panel.x + panel.w - 31.8, (h - 21.0) / 2.0 + 0.3, 21.0, 21.0);
        match ctx.art {
            Some(a) => g.art(a, art, 6.0),
            None => {
                g.fill(art, 6.0, Color(ctx.theme.fg, 0.1));
                g.icon("\u{E8D6}", art, 10.0, Color(ctx.theme.fg, 0.6));
            }
        }
        g.fade = base;
    }
    // Camera and microphone in use, as small marks along the bottom.
    let marks: Vec<u32> = [(ctx.shared.stats.camera, 0x30D158u32), (ctx.cfg.show_mic && ctx.shared.stats.mic, 0xFF9F0A)]
        .iter()
        .filter_map(|(on, c)| on.then_some(*c))
        .collect();
    let mut x = panel.x + panel.w / 2.0 - marks.len() as f32 * 7.0 + 2.0;
    for color in marks {
        g.fill(rect(x, h - 3.0, 10.0, 2.0), 1.0, Color(color, 1.0));
        x += 14.0;
    }
}

fn popup(g: &mut Gfx, ctx: &ui::Ctx, kind: Popup, panel: Rect) {
    let t = ctx.theme;
    let r = rect(panel.x + 18.0, 0.0, panel.w - 36.0, panel.h - 2.0);
    match kind {
        Popup::Volume => {
            let a = &ctx.shared.audio;
            let glyph = if a.muted { "\u{E74F}" } else { "\u{E767}" };
            g.icon(glyph, rect(r.x, r.y, 20.0, r.h), 14.0, Color(t.fg, 1.0));
            let bar = rect(r.x + 30.0, r.h / 2.0 - 2.5, r.w - 74.0, 5.0);
            g.fill(bar, 2.5, Color(ui::accent(ctx), 0.2));
            let level = if a.muted { 0.0 } else { a.volume };
            g.fill(rect(bar.x, bar.y, bar.w * level, bar.h), 2.5, Color(ui::accent(ctx), 1.0));
            g.text(&format!("{:.0}%", level * 100.0), rect(r.x + r.w - 40.0, r.y, 40.0, r.h), 11.5, true, Align::Right, Color(t.fg, 1.0));
        }
        Popup::Song => {
            g.icon("\u{E8D6}", rect(r.x, r.y, 20.0, r.h), 13.0, Color(ui::accent(ctx), 1.0));
            g.text(&ctx.shared.media.title, rect(r.x + 28.0, r.y, r.w - 28.0, r.h), 12.0, true, Align::Center, Color(t.fg, 1.0));
        }
    }
}

fn mouse_down() -> bool {
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(1) < 0 }
}

/// True when the top app window on the island's monitor covers all of it.
/// This looks at what is on that monitor rather than at the focused window, so
/// clicking over to another screen does not bring the island back.
fn fullscreen_app(own: HWND) -> bool {
    struct Search {
        own: HWND,
        monitor: HMONITOR,
        area: RECT,
        full: bool,
    }
    unsafe extern "system" fn visit(window: HWND, data: LPARAM) -> BOOL {
        let search = &mut *(data.0 as *mut Search);
        if window == search.own || !IsWindowVisible(window).as_bool() || IsIconic(window).as_bool() {
            return TRUE;
        }
        // Overlays, tooltips and click-through layers sit above real apps.
        let ex = GetWindowLongW(window, GWL_EXSTYLE) as u32;
        if ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0) != 0 {
            return TRUE;
        }
        // Suspended store apps and other virtual desktops report as visible.
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(window, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
        if cloaked != 0 || MonitorFromWindow(window, MONITOR_DEFAULTTONULL) != search.monitor {
            return TRUE;
        }
        let mut class = [0u16; 64];
        let len = GetClassNameW(window, &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..len]);
        if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd") {
            return TRUE;
        }
        let mut r = RECT::default();
        if GetWindowRect(window, &mut r).is_err() {
            return TRUE;
        }
        let m = search.area;
        let covers = r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom;
        // Small dialogs and picture-in-picture players do not end full screen.
        let size = |r: &RECT| (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
        if !covers && size(&r) < size(&m) / 4 {
            return TRUE;
        }
        // A maximised window keeps its caption; true full screen is not one.
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        let maximised = IsZoomed(window).as_bool() && style & WS_CAPTION.0 == WS_CAPTION.0;
        search.full = covers && !maximised;
        FALSE
    }
    unsafe {
        let monitor = MonitorFromWindow(own, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        let mut search = Search { own, monitor, area: info.rcMonitor, full: false };
        // Windows are visited front to back; stopping early reports as an error.
        let _ = EnumWindows(Some(visit), LPARAM(&mut search as *mut Search as isize));
        search.full
    }
}

// ---------------------------------------------------------------- menu

fn startup_enabled() -> bool {
    unsafe {
        let mut size = 0u32;
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, Some(&mut size)).is_ok()
    }
}

fn set_startup(on: bool) {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE, &mut key).is_err() {
            return;
        }
        if on {
            let mut path = [0u16; 1024];
            let len = GetModuleFileNameW(None, &mut path) as usize;
            let quoted: Vec<u16> = std::iter::once(34u16)
                .chain(path[..len].iter().copied())
                .chain([34, 0])
                .collect();
            let bytes = std::slice::from_raw_parts(quoted.as_ptr() as *const u8, quoted.len() * 2);
            let _ = RegSetValueExW(key, RUN_VALUE, 0, REG_SZ, Some(bytes));
        } else {
            let _ = RegDeleteValueW(key, RUN_VALUE);
        }
        let _ = RegCloseKey(key);
    }
}

const PINNED: usize = 1;
const NOTCH: usize = 2;
const VOLUME: usize = 3;
const SONG: usize = 4;
const FULLSCREEN: usize = 5;
const CLOCK: usize = 6;
const STARTUP: usize = 7;
const SETTINGS: usize = 8;
const RELOAD: usize = 9;
const QUIT: usize = 10;
const UPDATE_NOW: usize = 12;
const UPDATE_AUTO: usize = 13;
/// Posted by the updater thread once the new exe is in place.
const WM_UPDATED: u32 = WM_APP + 1;
const MIC: usize = 11;
const THEME_BASE: usize = 100;

/// The list behind the switcher's "+N" slot.
fn show_sources(hwnd: HWND) {
    let Some(media) = with_app(|a| {
        a.menu_open = true;
        a.state.lock().unwrap().media.clone()
    }) else {
        return;
    };
    let choice = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, source) in media.sources.iter().enumerate() {
            let label = if source.playing { format!("{} (playing)", source.name) } else { source.name.clone() };
            let text: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
            let flags = if source.id == media.source { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, flags, i + 1, PCWSTR(text.as_ptr()));
        }
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, p.x, p.y, 0, hwnd, None);
        let _ = DestroyMenu(menu);
        picked.0 as usize
    };
    with_app(|a| {
        a.menu_open = false;
        if choice > 0 {
            a.pick_source(choice - 1);
        }
    });
}

fn show_menu(hwnd: HWND) {
    let Some(cfg) = with_app(|a| {
        a.menu_open = true;
        a.cfg.clone()
    }) else {
        return;
    };
    // The app is not borrowed while the menu runs, so the timer keeps animating.
    let choice = unsafe {
        let (Ok(menu), Ok(themes)) = (CreatePopupMenu(), CreatePopupMenu()) else { return };
        let add = |m: HMENU, id: usize, label: &str, checked: bool| {
            let text: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
            let flags = if checked { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(m, flags, id, PCWSTR(text.as_ptr()));
        };
        for (i, t) in config::THEMES.iter().enumerate() {
            add(themes, THEME_BASE + i, t.name, cfg.theme == i);
        }
        let _ = AppendMenuW(menu, MF_POPUP, themes.0 as usize, w!("Theme"));
        add(menu, PINNED, "Pin open", cfg.pinned);
        add(menu, NOTCH, "Show dock (off = ultra-small bar)", cfg.show_notch);
        add(menu, VOLUME, "Pop up on volume change", cfg.volume_popup);
        add(menu, SONG, "Pop up on new song", cfg.song_popup);
        add(menu, FULLSCREEN, "Hide in full screen", cfg.hide_on_fullscreen);
        add(menu, CLOCK, "24-hour clock", cfg.clock_24h);
        add(menu, MIC, "Show microphone indicator", cfg.show_mic);
        add(menu, STARTUP, "Start with Windows", startup_enabled());
        add(menu, UPDATE_AUTO, "Check for updates automatically", cfg.auto_update);
        add(menu, UPDATE_NOW, "Check for updates", false);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        add(menu, SETTINGS, "Open settings file", false);
        add(menu, RELOAD, "Reload settings", false);
        add(menu, QUIT, "Quit", false);
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, p.x, p.y, 0, hwnd, None);
        let _ = DestroyMenu(menu);
        picked.0 as usize
    };
    with_app(|a| {
        a.menu_open = false;
        match choice {
            0 => return,
            PINNED => {
                a.cfg.pinned = !a.cfg.pinned;
            }
            NOTCH => a.cfg.show_notch = !a.cfg.show_notch,
            VOLUME => a.cfg.volume_popup = !a.cfg.volume_popup,
            SONG => a.cfg.song_popup = !a.cfg.song_popup,
            FULLSCREEN => a.cfg.hide_on_fullscreen = !a.cfg.hide_on_fullscreen,
            CLOCK => a.cfg.clock_24h = !a.cfg.clock_24h,
            MIC => a.cfg.show_mic = !a.cfg.show_mic,
            STARTUP => {
                set_startup(!startup_enabled());
                return;
            }
            UPDATE_AUTO => {
                a.cfg.auto_update = !a.cfg.auto_update;
                update::AUTO.store(a.cfg.auto_update, std::sync::atomic::Ordering::Relaxed);
            }
            UPDATE_NOW => {
                let target = hwnd.0 as isize;
                update::check_now(move |outcome| unsafe {
                    match outcome {
                        update::Outcome::Installed => {
                            let _ = PostMessageW(HWND(target as *mut _), WM_UPDATED, WPARAM(0), LPARAM(0));
                        }
                        update::Outcome::UpToDate => {
                            MessageBoxW(None, w!("Notch Island is up to date."), w!("Notch Island"), MB_OK | MB_ICONINFORMATION);
                        }
                        update::Outcome::Failed => {
                            MessageBoxW(None, w!("Couldn't check for updates. Are you online?"), w!("Notch Island"), MB_OK | MB_ICONWARNING);
                        }
                    }
                });
                return;
            }
            SETTINGS => {
                let _ = std::process::Command::new("notepad.exe").arg(config::path()).spawn();
                return;
            }
            RELOAD => {
                a.cfg = config::load();
                update::AUTO.store(a.cfg.auto_update, std::sync::atomic::Ordering::Relaxed);
                a.state.lock().unwrap().weather_location = a.cfg.weather_location.clone();
                return;
            }
            QUIT => unsafe {
                PostQuitMessage(0);
                return;
            },
            id => a.cfg.theme = id.saturating_sub(THEME_BASE),
        }
        config::save(&a.cfg);
        a.paint(hwnd);
    });
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let point = |a: &App| {
        let x = (lparam.0 & 0xFFFF) as u16 as i16 as f32;
        let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as f32;
        (x / a.gfx.scale, y / a.gfx.scale)
    };
    match msg {
        WM_TIMER => {
            with_app(|a| a.tick(hwnd));
        }
        WM_LBUTTONDOWN => {
            with_app(|a| {
                let (x, y) = point(a);
                a.click(hwnd, x, y);
            });
            if with_app(|a| std::mem::take(&mut a.list_sources)) == Some(true) {
                show_sources(hwnd);
            }
        }
        WM_LBUTTONUP => {
            with_app(|a| {
                let (x, _) = point(a);
                a.release(x);
            });
        }
        WM_RBUTTONUP => show_menu(hwnd),
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
            with_app(|a| a.wheel(hwnd, delta < 0));
        }
        WM_DISPLAYCHANGE => {
            with_app(|a| {
                a.origin.x = unsafe { GetSystemMetrics(SM_CXSCREEN) - a.gfx.width } / 2;
                a.paint(hwnd);
            });
        }
        WM_UPDATED => {
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe).arg("--relaunch").spawn();
            }
            unsafe { PostQuitMessage(0) };
        }
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}
