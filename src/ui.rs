//! The expanded views, laid out like the Windhawk mod's dashboards.

use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::config::{Config, Theme};
use crate::gfx::{rect, Align, Art, Color, Gfx, Rect};
use crate::services::{Media, Shared};
use crate::switcher::Switcher;

/// The size of Hitodama's open player at 100% scaling.
pub const PANEL_W: f32 = 380.0;
pub const PANEL_H: f32 = 154.0;

#[derive(Clone, Copy, PartialEq)]
pub enum View {
    Media,
    Calendar,
    Weather,
    System,
}

pub const VIEWS: [View; 4] = [View::Media, View::Calendar, View::Weather, View::System];

#[derive(Clone, Copy)]
pub enum Action {
    Show(View),
    PlayPause,
    Next,
    Prev,
    /// An app in the switcher: its place in the list, and the slot it sits in.
    Source(usize, usize),
    MoreSources(usize),
    Pin,
    Seek,
    Month(i32),
    ThisMonth,
}

pub struct Ctx<'a> {
    pub shared: &'a Shared,
    pub cfg: &'a Config,
    pub theme: &'a Theme,
    pub art: Option<&'a Art>,
    pub month_offset: i32,
    pub bars: &'a [f32; 7],
    /// Travel of the wavy progress line, in radians.
    pub wave: f32,
    pub switcher: &'a Switcher,
}

pub type Hits = Vec<(Rect, Action)>;

const AMBER: u32 = 0xE9A83A;
const RED: u32 = 0xE5544B;

pub const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
    "November", "December",
];
const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

fn weather_icon(code: u32) -> &'static str {
    match code {
        113 => "\u{E706}",
        200 | 386 | 389 | 392 | 395 => "\u{E945}",
        _ => "\u{E753}",
    }
}

fn card(g: &Gfx, ctx: &Ctx, r: Rect) {
    g.fill(r, 10.0, Color(accent(ctx), 0.1));
}

pub fn draw_view(g: &mut Gfx, ctx: &Ctx, view: View, panel: Rect, hits: &mut Hits) {
    let inner = rect(panel.x + 18.0, panel.y + 15.0, panel.w - 48.0, panel.h - 28.0);
    match view {
        View::Media => media(g, ctx, panel, hits),
        View::Calendar => calendar(g, ctx, inner, hits),
        View::Weather => weather(g, ctx, inner),
        View::System => system(g, ctx, inner),
    }
}

/// Page dots and privacy dots, which stay put while views slide.
pub fn draw_chrome(g: &mut Gfx, ctx: &Ctx, position: f32, panel: Rect, hits: &mut Hits) {
    // Hitodama's player has no page dots, so they fade in on the other views.
    let shown = position.clamp(0.0, 1.0);
    let base = g.fade;
    g.fade = base * shown;
    let x = panel.x + panel.w - 14.0;
    let top = panel.y + panel.h / 2.0 - (VIEWS.len() as f32 - 1.0) * 5.0;
    for (i, v) in VIEWS.iter().enumerate() {
        let y = top + i as f32 * 10.0;
        let on = (1.0 - (i as f32 - position).abs()).clamp(0.0, 1.0);
        g.circle(x, y, 2.2 + 0.6 * on, Color(accent(ctx), 0.3 + 0.7 * on));
        if shown > 0.5 {
            hits.push((rect(x - 7.0, y - 5.0, 14.0, 10.0), Action::Show(*v)));
        }
    }
    g.fade = base;
    // Privacy dots, same colours as the mod.
    let mut px = panel.x + 10.0;
    if ctx.shared.stats.camera {
        g.circle(px, panel.y + 9.0, 3.0, Color(0x30D158, 1.0));
        px += 9.0;
    }
    if ctx.cfg.show_mic && ctx.shared.stats.mic {
        g.circle(px, panel.y + 9.0, 3.0, Color(0xFF9F0A, 1.0));
    }
}

/// Keeps the artwork's hue but softens it to Hitodama's pastel accent.
pub fn pastel(color: u32) -> u32 {
    let c = [(color >> 16) & 255, (color >> 8) & 255, color & 255].map(|v| v as f32 / 255.0);
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    let l = (max + min) / 2.0;
    let d = max - min;
    let s = if d < 0.001 { 0.0 } else { d / (1.0 - (2.0 * l - 1.0).abs()).max(0.001) };
    let (new_l, new_s) = (0.655, if s < 0.08 { s } else { (s * 1.5).min(0.62) });
    let chroma = (1.0 - (2.0f32 * new_l - 1.0).abs()) * new_s;
    let out = c.map(|v| {
        let unit = if d < 0.001 { 0.5 } else { (v - min) / d };
        ((new_l + (unit - 0.5) * chroma).clamp(0.0, 1.0) * 255.0) as u32
    });
    (out[0] << 16) | (out[1] << 8) | out[2]
}

/// Darkens a colour towards black.
pub fn shade(color: u32, amount: f32) -> u32 {
    let c = |shift: u32| ((((color >> shift) & 255) as f32 * amount) as u32) << shift;
    c(16) | c(8) | c(0)
}

/// The artwork's colour (the theme's own without artwork), deepened on light themes.
pub fn accent(ctx: &Ctx) -> u32 {
    let color = pastel(ctx.art.and_then(|a| a.accent).unwrap_or(ctx.theme.accent));
    if is_light(ctx.theme) {
        shade(color, 0.7)
    } else {
        color
    }
}

pub fn is_light(theme: &Theme) -> bool {
    let c = |shift: u32| (theme.bg >> shift) & 255;
    c(16) + c(8) + c(0) > 384
}

/// Secondary text: the theme's, carrying a little of the accent.
fn muted(ctx: &Ctx) -> u32 {
    blend(ctx.theme.sub, accent(ctx), 0.35)
}

/// Moves one colour part of the way towards another.
pub fn blend(from: u32, to: u32, amount: f32) -> u32 {
    let c = |shift: u32| {
        let a = ((from >> shift) & 255) as f32;
        let b = ((to >> shift) & 255) as f32;
        ((a + (b - a) * amount).clamp(0.0, 255.0) as u32) << shift
    };
    c(16) | c(8) | c(0)
}

fn time_text(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The dock's five-bar meter, which rests as a row of dots.
pub fn dock_bars(g: &Gfx, bars: &[f32; 7], x: f32, mid: f32, color: u32) {
    for (i, level) in bars.iter().skip(1).take(5).enumerate() {
        let h = 2.6 + level * 11.0;
        g.fill(rect(x + i as f32 * 4.75, mid - h / 2.0, 2.6, h), 1.3, Color(color, 0.9));
    }
}

fn media(g: &mut Gfx, ctx: &Ctx, p: Rect, hits: &mut Hits) {
    let t = ctx.theme;
    let m: &Media = &ctx.shared.media;
    if !m.active {
        g.icon("\u{E8D6}", rect(p.x, p.y + 30.0, p.w, 40.0), 28.0, Color(t.sub, 0.8));
        g.text("Nothing playing", rect(p.x, p.y + 80.0, p.w, 22.0), 14.0, true, Align::Center, Color(t.fg, 1.0));
        g.text("Start a song or video", rect(p.x, p.y + 102.0, p.w, 18.0), 11.5, false, Align::Center, Color(t.sub, 1.0));
        return;
    }
    let accent = accent(ctx);
    let ink = t.fg;
    let muted = muted(ctx);

    // Everything about the track slides and fades while switching apps.
    let (alpha, dx) = ctx.switcher.content();
    let base = g.fade;
    g.fade = base * alpha;
    let still = p;
    let p = rect(p.x + dx, p.y, p.w, p.h);

    let art = rect(p.x + 18.0, p.y + 24.0, 46.0, 46.0);
    match ctx.art {
        Some(a) => g.art(a, art, 12.0),
        None => {
            g.fill(art, 12.0, Color(ink, 0.08));
            g.icon("\u{E8D6}", art, 18.0, Color(muted, 1.0));
        }
    }
    let tx = p.x + 75.5;
    g.text(&m.title, rect(tx, p.y + 26.4, 258.0, 20.0), 14.1, false, Align::Left, Color(t.fg, 1.0));
    g.text(&m.artist, rect(tx, p.y + 47.4, 270.0, 18.0), 12.1, false, Align::Left, Color(muted, 1.0));

    // Elapsed, wavy played part, flat remainder with an end dot, total.
    let pos = m.now_position();
    let y = p.y + 86.0;
    g.text(&time_text(pos), rect(p.x + 18.0, y - 8.6, 36.0, 18.0), 10.3, false, Align::Left, Color(muted, 1.0));
    let total = if m.duration > 0.0 { time_text(m.duration) } else { "live".into() };
    g.text(&total, rect(p.x + 326.0, y - 8.6, 36.0, 18.0), 10.3, false, Align::Right, Color(muted, 1.0));
    let (start, end) = (p.x + 57.5, p.x + 323.0);
    let share = if m.duration > 0.0 { (pos / m.duration).clamp(0.0, 1.0) as f32 } else { 0.0 };
    let head = start + (end - start) * share;
    let rest = (head + 5.0).max(start + 5.0);
    if rest < end - 3.0 {
        g.fill(rect(rest, y - 1.25, end - 3.0 - rest, 2.5), 1.25, Color(ink, 0.2));
    }
    g.circle(end - 1.0, y, 2.0, Color(accent, 1.0));
    let length = (head - start).max(3.0);
    let steps = (length / 1.5).ceil() as usize;
    let line: Vec<(f32, f32)> = (0..=steps)
        .map(|i| {
            let x = length * i as f32 / steps as f32;
            (start + x, y - (x / 22.0 * std::f32::consts::TAU - ctx.wave).sin() * 2.2)
        })
        .collect();
    g.stroke(&line, 2.6, Color(accent, 1.0));
    if m.duration > 0.0 {
        hits.push((rect(start, y - 9.0, end - start, 18.0), Action::Seek));
    }

    g.fade = base;
    let p = still;

    // Pin button, where Hitodama has its lock.
    let pin = rect(p.x + 346.0, p.y + 12.0, 22.0, 22.0);
    g.circle(p.x + 357.0, p.y + 23.0, 11.0, Color(ink, if ctx.cfg.pinned { 0.2 } else { 0.07 }));
    let glyph = if ctx.cfg.pinned { "\u{E72E}" } else { "\u{E785}" };
    g.icon(glyph, pin, 11.0, Color(if ctx.cfg.pinned { accent } else { muted }, 1.0));
    hits.push((pin, Action::Pin));
    ctx.switcher.draw(g, ctx, p.x + 368.0, p.y + 122.0, hits);

    let cx = p.x + p.w / 2.0;
    let cy = p.y + 122.0;
    let play = rect(cx - 28.0, p.y + 102.0, 56.0, 40.0);
    g.fill(play, 14.0, Color(accent, 1.0));
    let dark = if is_light(t) { t.bg } else { shade(accent, 0.2) };
    if m.playing {
        g.fill(rect(cx - 4.8, cy - 5.5, 3.4, 11.0), 0.8, Color(dark, 1.0));
        g.fill(rect(cx + 1.4, cy - 5.5, 3.4, 11.0), 0.8, Color(dark, 1.0));
    } else {
        g.triangle((cx - 3.8, cy - 5.8), (cx + 6.0, cy), (cx - 3.8, cy + 5.8), Color(dark, 1.0));
    }
    hits.push((play, Action::PlayPause));
    let white = Color(ink, 1.0);
    let back = cx - 56.0;
    g.fill(rect(back - 5.0, cy - 4.8, 2.0, 9.6), 0.5, white);
    g.triangle((back - 2.6, cy), (back + 5.0, cy - 4.8), (back + 5.0, cy + 4.8), white);
    hits.push((rect(back - 16.0, cy - 16.0, 32.0, 32.0), Action::Prev));
    let ahead = cx + 56.0;
    g.fill(rect(ahead + 3.0, cy - 4.8, 2.0, 9.6), 0.5, white);
    g.triangle((ahead + 2.6, cy), (ahead - 5.0, cy - 4.8), (ahead - 5.0, cy + 4.8), white);
    hits.push((rect(ahead - 16.0, cy - 16.0, 32.0, 32.0), Action::Next));
}

fn days_in_month(year: i32, month: i32) -> i32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Zeller's congruence, returning 0 for Sunday.
fn weekday(year: i32, month: i32, day: i32) -> i32 {
    let (y, m) = if month < 3 { (year - 1, month + 12) } else { (year, month) };
    let h = (day + 13 * (m + 1) / 5 + y + y / 4 - y / 100 + y / 400) % 7;
    (h + 6) % 7
}

fn calendar(g: &mut Gfx, ctx: &Ctx, r: Rect, hits: &mut Hits) {
    let t = ctx.theme;
    let (hue, soft) = (accent(ctx), muted(ctx));
    let now = unsafe { GetLocalTime() };
    let total = now.wYear as i32 * 12 + now.wMonth as i32 - 1 + ctx.month_offset;
    let (year, month) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let today = ctx.month_offset == 0;

    let side = rect(r.x - 4.0, r.y - 2.0, 94.0, r.h + 4.0);
    card(g, ctx, side);
    g.text(MONTHS[(month - 1) as usize], rect(side.x, side.y + 8.0, side.w, 18.0), 12.5, true, Align::Center, Color(hue, 1.0));
    g.text(&year.to_string(), rect(side.x, side.y + 25.0, side.w, 15.0), 10.5, false, Align::Center, Color(soft, 1.0));
    g.text(&now.wDay.to_string(), rect(side.x, side.y + 40.0, side.w, 46.0), 36.0, true, Align::Center, Color(t.fg, 1.0));
    g.text(DAYS[now.wDayOfWeek as usize % 7], rect(side.x, side.y + side.h - 25.0, side.w, 18.0), 11.0, true, Align::Center, Color(soft, 1.0));
    hits.push((side, Action::ThisMonth));

    let gx = r.x + 104.0;
    let cell = (r.x + r.w - gx) / 7.0;
    for (i, d) in ["S", "M", "T", "W", "T", "F", "S"].iter().enumerate() {
        g.text(d, rect(gx + i as f32 * cell, r.y - 2.0, cell, 17.0), 11.0, true, Align::Center, Color(soft, 0.8));
    }
    let first = weekday(year, month, 1);
    let count = days_in_month(year, month);
    let rows = (first + count + 6) / 7;
    let row_h = (r.h - 19.0) / rows as f32;
    for day in 1..=count {
        let slot = first + day - 1;
        let (col, row) = (slot % 7, slot / 7);
        let area = rect(gx + col as f32 * cell, r.y + 19.0 + row as f32 * row_h, cell, row_h);
        let weekend = col == 0 || col == 6;
        let mut color = Color(if weekend { soft } else { t.fg }, if weekend { 0.75 } else { 1.0 });
        if today && day == now.wDay as i32 {
            g.circle(area.x + area.w / 2.0, area.y + area.h / 2.0, (row_h / 2.0).min(11.0), Color(hue, 1.0));
            color = Color(t.bg, 1.0);
        }
        g.text(&day.to_string(), area, 11.0, true, Align::Center, color);
    }
    // Left half of the grid goes back a month, right half goes forward.
    let half = (r.x + r.w - gx) / 2.0;
    hits.push((rect(gx, r.y - 2.0, half, 19.0), Action::Month(-1)));
    hits.push((rect(gx + half, r.y - 2.0, half, 19.0), Action::Month(1)));
}

fn weather(g: &mut Gfx, ctx: &Ctx, r: Rect) {
    let t = ctx.theme;
    let (hue, soft) = (accent(ctx), muted(ctx));
    let w = &ctx.shared.weather;
    if !w.ok {
        g.text("Fetching weather\u{2026}", r, 13.0, false, Align::Center, Color(soft, 1.0));
        return;
    }
    let left = r.w * 0.5;
    g.text(&w.place, rect(r.x, r.y, left, 18.0), 12.0, false, Align::Left, Color(soft, 1.0));
    g.icon(weather_icon(w.code), rect(r.x, r.y + 30.0, 46.0, 46.0), 32.0, Color(hue, 1.0));
    g.text(&format!("{}\u{B0}", w.temp), rect(r.x + 56.0, r.y + 26.0, left - 56.0, 54.0), 38.0, true, Align::Left, Color(t.fg, 1.0));
    g.text(&w.desc, rect(r.x, r.y + 90.0, left - 6.0, 22.0), 13.5, true, Align::Left, Color(t.fg, 0.9));
    g.fill(rect(r.x + left, r.y + 8.0, 1.0, r.h - 16.0), 0.0, Color(hue, 0.25));
    let items = [
        ("", "Wind", w.wind.clone()),
        ("\u{E9CA}", "Feels like", format!("{}\u{B0}", w.feels)),
        ("\u{EB42}", "Humidity", format!("{}%", w.humidity)),
    ];
    for (i, (glyph, label, value)) in items.iter().enumerate() {
        let c = rect(r.x + left + 12.0, r.y - 1.0 + i as f32 * 43.0, r.w - left - 12.0, 40.0);
        card(g, ctx, c);
        if glyph.is_empty() {
            // The icon font has no plain wind glyph, so draw three strokes.
            for (n, len) in [14.0, 10.0, 12.0].iter().enumerate() {
                g.fill(rect(c.x + 10.0, c.y + 12.0 + n as f32 * 5.0, *len, 2.0), 1.0, Color(hue, 0.8));
            }
        } else {
            g.icon(glyph, rect(c.x + 6.0, c.y + 6.0, 22.0, 22.0), 13.0, Color(hue, 0.8));
        }
        g.text(label, rect(c.x + 34.0, c.y + 3.0, c.w - 40.0, 16.0), 10.5, false, Align::Left, Color(soft, 1.0));
        g.text(value, rect(c.x + 34.0, c.y + 19.0, c.w - 40.0, 18.0), 13.0, true, Align::Left, Color(t.fg, 1.0));
    }
}

fn rate(bps: f64) -> String {
    if bps >= 1e6 {
        format!("{:.1} Mbps", bps / 1e6)
    } else {
        format!("{:.0} Kbps", bps / 1e3)
    }
}

fn system(g: &mut Gfx, ctx: &Ctx, r: Rect) {
    let t = ctx.theme;
    let (hue, soft) = (accent(ctx), muted(ctx));
    let s = &ctx.shared.stats;
    let up = format!("{}h {:02}m", s.uptime_s / 3600, s.uptime_s / 60 % 60);
    g.text("Hardware Monitor", rect(r.x, r.y - 5.0, r.w, 18.0), 12.0, true, Align::Left, Color(t.fg, 1.0));
    g.text(&format!("Up {up}"), rect(r.x, r.y - 5.0, r.w, 18.0), 10.5, false, Align::Right, Color(soft, 1.0));
    let gpu = s.gpu.map_or("n/a".to_string(), |v| format!("{v:.0}%"));
    let items: [(&str, &str, String, Option<f32>); 6] = [
        ("\u{E950}", "CPU", format!("{:.0}%", s.cpu), Some(s.cpu)),
        ("\u{E898}", "NET UP", rate(s.up_bps), None),
        ("\u{E964}", "RAM", format!("{:.1} / {:.1} GB", s.ram_used_gb, s.ram_total_gb), Some(s.ram)),
        ("\u{E896}", "NET DOWN", rate(s.down_bps), None),
        ("\u{E7F4}", "GPU", gpu, Some(s.gpu.unwrap_or(0.0))),
        ("\u{EDA2}", "DISK C:", format!("{:.0}%", s.disk), Some(s.disk)),
    ];
    let w = (r.w - 8.0) / 2.0;
    for (i, (glyph, label, value, load)) in items.iter().enumerate() {
        let c = rect(r.x + (i % 2) as f32 * (w + 8.0), r.y + 17.0 + (i / 2) as f32 * 37.0, w, 34.0);
        card(g, ctx, c);
        let color = match load {
            Some(v) if *v >= 90.0 => RED,
            Some(v) if *v >= 75.0 => AMBER,
            _ => hue,
        };
        g.icon(glyph, rect(c.x + 5.0, c.y + 6.0, 22.0, 22.0), 13.0, Color(color, 1.0));
        g.text(label, rect(c.x + 33.0, c.y + 1.0, c.w - 38.0, 13.0), 9.0, false, Align::Left, Color(soft, 1.0));
        g.text(value, rect(c.x + 33.0, c.y + 13.0, c.w - 38.0, 16.0), 11.5, true, Align::Left, Color(t.fg, 1.0));
        if let Some(v) = load {
            let bar = rect(c.x + 33.0, c.y + 29.5, c.w - 42.0, 2.5);
            g.fill(bar, 1.2, Color(hue, 0.2));
            g.fill(rect(bar.x, bar.y, bar.w * (v / 100.0).clamp(0.02, 1.0), bar.h), 1.2, Color(color, 1.0));
        }
    }
}
