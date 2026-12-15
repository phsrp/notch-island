//! The Windhawk mod's source switcher: a pill with one round slot per app that
//! has media open, a ring that slides to the one being shown, and a green dot
//! on those that are playing. Shown only with two or more apps.

use crate::gfx::{rect, Align, Color, Gfx, Rect};
use crate::services::{Media, Source};
use crate::ui::{self, Action, Ctx, Hits};

// Sizes and timings are the mod's.
const HEIGHT: f32 = 30.0;
const SLOT: f32 = 26.0;
const GAP: f32 = 2.0;
const PAD: f32 = 2.0;
const ICON: f32 = 16.0;
const MAX_SLOTS: usize = 3;
const SLIDE: f32 = 0.30;
const SHIFT: f32 = 14.0;
const OUT: f32 = 0.17;
const IN: f32 = 0.24;
const HOLD_LIMIT: f32 = 1.5;

#[derive(Clone, Copy, PartialEq)]
pub enum Slot {
    Source(usize),
    /// The "+N" slot, which lists everything.
    More(usize),
}

/// With more than three apps: the first, the shown one, and "+N" for the rest.
pub fn slots(count: usize, active: usize) -> Vec<Slot> {
    if count < 2 {
        Vec::new()
    } else if count <= MAX_SLOTS {
        (0..count).map(Slot::Source).collect()
    } else {
        vec![Slot::Source(0), Slot::Source(if active >= 2 { active } else { 1 }), Slot::More(count - 2)]
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Rest,
    /// The old track slides away.
    Out,
    /// Nothing is shown while the media worker changes apps.
    Hold,
    /// The new track slides in.
    In,
}

pub struct Switcher {
    phase: Phase,
    time: f32,
    target: String,
    direction: f32,
    ring: f32,
    from: f32,
    to: f32,
    slide: f32,
    count: usize,
    hover: [f32; MAX_SLOTS],
    press: [f32; MAX_SLOTS],
}

fn ease_in_out(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x < 0.5 { 4.0 * x * x * x } else { 1.0 - (-2.0 * x + 2.0).powi(3) / 2.0 }
}

fn active_index(media: &Media) -> usize {
    media.sources.iter().position(|s| s.id == media.source).unwrap_or(0)
}

impl Switcher {
    pub fn new() -> Switcher {
        Switcher { phase: Phase::Rest, time: 0.0, target: String::new(), direction: 1.0, ring: 0.0, from: 0.0, to: 0.0, slide: 1.0, count: 0, hover: [0.0; MAX_SLOTS], press: [0.0; MAX_SLOTS] }
    }

    /// Starts moving to another app. The worker is only told once the old track has left.
    pub fn pick(&mut self, media: &Media, index: usize) -> Option<String> {
        let source = media.sources.get(index)?;
        let active = active_index(media);
        if self.phase == Phase::Rest && index == active {
            return None;
        }
        self.direction = if index >= active { 1.0 } else { -1.0 };
        self.target = source.id.clone();
        match self.phase {
            Phase::Out => None,
            Phase::Hold => {
                self.time = 0.0;
                Some(self.target.clone())
            }
            _ => {
                self.phase = Phase::Out;
                self.time = 0.0;
                None
            }
        }
    }

    /// Advances the animations. Returns whether anything moved, and the app to
    /// switch to when its moment has come.
    pub fn step(&mut self, media: &Media, hovered: Option<usize>, pressed: bool, dt: f32) -> (bool, Option<String>) {
        let mut request = None;
        let mut moving = self.phase != Phase::Rest;
        self.time += dt;
        match self.phase {
            Phase::Out if self.time >= OUT => {
                request = Some(self.target.clone());
                self.phase = Phase::Hold;
                self.time = 0.0;
            }
            Phase::Hold if media.source == self.target || self.time > HOLD_LIMIT => {
                self.phase = Phase::In;
                self.time = 0.0;
            }
            Phase::In if self.time >= IN => self.phase = Phase::Rest,
            _ => {}
        }

        // The ring points at the app being switched to as soon as it is picked.
        let shown = if self.phase == Phase::Rest {
            active_index(media)
        } else {
            media.sources.iter().position(|s| s.id == self.target).unwrap_or_else(|| active_index(media))
        };
        let layout = slots(media.sources.len(), active_index(media));
        let target = layout.iter().position(|s| *s == Slot::Source(shown)).unwrap_or(0) as f32;
        if layout.len() != self.count {
            self.count = layout.len();
            (self.ring, self.from, self.to, self.slide) = (target, target, target, 1.0);
            self.hover = [0.0; MAX_SLOTS];
            self.press = [0.0; MAX_SLOTS];
        } else if target != self.to {
            (self.from, self.to, self.slide) = (self.ring, target, 0.0);
        }
        if self.slide < 1.0 {
            self.slide = (self.slide + dt / SLIDE).min(1.0);
            self.ring = self.from + (self.to - self.from) * ease_in_out(self.slide);
            moving = true;
        }

        for i in 0..MAX_SLOTS {
            let over = hovered == Some(i);
            let goals = [
                (&mut self.hover[i], over, 0.09),
                (&mut self.press[i], over && pressed, if over && pressed { 0.025 } else { 0.075 }),
            ];
            for (value, on, tau) in goals {
                let goal = if on { 1.0 } else { 0.0 };
                if *value != goal {
                    *value += (goal - *value) * (1.0 - (-dt / tau).exp());
                    if (goal - *value).abs() < 0.004 {
                        *value = goal;
                    }
                    moving = true;
                }
            }
        }
        (moving, request)
    }

    /// Opacity and sideways offset of the track details during a switch.
    pub fn content(&self) -> (f32, f32) {
        match self.phase {
            Phase::Rest => (1.0, 0.0),
            Phase::Out => {
                let e = (self.time / OUT).clamp(0.0, 1.0).powi(2);
                (1.0 - e, -self.direction * SHIFT * e)
            }
            Phase::Hold => (0.0, -self.direction * SHIFT),
            Phase::In => {
                let e = 1.0 - (1.0 - (self.time / IN).clamp(0.0, 1.0)).powi(3);
                (e, self.direction * SHIFT * (1.0 - e))
            }
        }
    }

    /// Draws the pill with its right edge at `right`, centred on `mid`.
    pub fn draw(&self, g: &mut Gfx, ctx: &Ctx, right: f32, mid: f32, hits: &mut Hits) {
        let media = &ctx.shared.media;
        let layout = slots(media.sources.len(), active_index(media));
        if layout.is_empty() {
            return;
        }
        let t = ctx.theme;
        let accent = ui::accent(ctx);
        let width = PAD * 2.0 + layout.len() as f32 * SLOT + (layout.len() - 1) as f32 * GAP;
        let left = right - width;
        g.fill(rect(left, mid - HEIGHT / 2.0, width, HEIGHT), HEIGHT / 2.0, Color(t.fg, 0.07));
        // The pill's apparent colour over the backdrop, for the ring around the dot.
        let under = ui::blend(ui::blend(t.bg, ui::pastel(ctx.art.and_then(|a| a.accent).unwrap_or(t.accent)), 0.2), t.fg, 0.07);

        let centre = |i: f32| left + PAD + SLOT / 2.0 + i * (SLOT + GAP);
        let ring = centre(self.ring);
        g.circle(ring, mid, SLOT / 2.0, Color(t.fg, 0.13));
        g.ring(ring, mid, SLOT / 2.0 - 0.75, 1.5, Color(accent, 1.0));

        for (i, slot) in layout.iter().enumerate() {
            let x = centre(i as f32);
            let lit = (1.0 - (self.ring - i as f32).abs()).clamp(0.0, 1.0).max(self.hover[i]);
            let opacity = 0.5 + 0.5 * lit;
            let s = 1.0 - 0.10 * self.press[i];
            let area: Rect = rect(x - 14.0, mid - 15.0, 28.0, 30.0);
            let slot_area = rect(x - SLOT / 2.0, mid - SLOT / 2.0, SLOT, SLOT);
            match slot {
                Slot::More(n) => {
                    g.text(&format!("+{n}"), slot_area, 10.5 * s, true, Align::Center, Color(t.fg, 0.55 + 0.45 * lit));
                    hits.push((area, Action::MoreSources(i)));
                }
                Slot::Source(index) => {
                    let source: &Source = &media.sources[*index];
                    let size = ICON * s;
                    let at = rect(x - size / 2.0, mid - size / 2.0, size, size);
                    let base = g.fade;
                    g.fade = base * opacity;
                    if !g.app_icon(&source.exe, at) {
                        g.text(&source.badge, slot_area, 10.0 * s, true, Align::Center, Color(t.fg, 1.0));
                    }
                    g.fade = base;
                    if source.playing {
                        g.circle(x + 9.5 * s, mid + 9.5 * s, 5.0 * s, Color(under, 1.0));
                        g.circle(x + 9.5 * s, mid + 9.5 * s, 3.5 * s, Color(0x30D461, 1.0));
                    }
                    hits.push((area, Action::Source(*index, i)));
                }
            }
        }
    }
}
