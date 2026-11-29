//! The Holo app list: every app A to Z, and search across apps, settings
//! pages and contacts. It slides up over Home.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use android_activity::AndroidApp;
use launcher_core::applist::AppRecord;
use launcher_core::drawer_geometry::DrawerMetrics;
use launcher_core::geometry::Insets;
use launcher_core::home::AppKey;
use launcher_core::longpress::{LONG_PRESS, LongPress};
use launcher_core::scroll::{ListGesture, Scroller};
use launcher_core::search::{self, SettingsPage};
use launcher_draw::batch::Batch;
use launcher_draw::{Rect, Rgba};

use crate::contacts::{self, Contact};
use crate::lookup;
use crate::fonts::Weight;
use crate::holo::{self, BLACK, WHITE};
use crate::home::{Touch, TouchKind};
use crate::icons::Icons;
use crate::render::Renderer;

const OPEN: Duration = Duration::from_millis(220);
const CLOSE: Duration = Duration::from_millis(180);
const PULL_CLOSE_DP: f32 = 80.0;
const MAX_CONTACTS: usize = 5;


#[derive(Clone, Debug, PartialEq)]
pub enum DrawerAction {
    None,
    /// The app, and where its icon is on screen (for the opening zoom).
    Launch(AppKey, Option<(f32, f32, f32, f32)>),
    Close,
    ShowKeyboard,
    ClearText,
    OpenSettings(&'static str),
    OpenContact(Contact),
    AskContacts,
    OpenAppDetails,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Permission {
    Unknown,
    Granted,
    Missing,
    /// Refused; `can_ask` says whether Android will still show its question.
    Refused { can_ask: bool },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Row {
    Settings(usize),
    Contact(usize),
    ContactsPrompt,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Field,
    Clear,
    HomeBar,
    App(usize),
    Row(Row),
}

#[derive(Clone, Copy, Debug)]
struct Slide {
    from: f32,
    to: f32,
    start: Instant,
    dur: Duration,
}

pub struct Drawer {
    /// 0 = hidden, 1 = fully open; `slide` animates between them.
    shown: f32,
    /// An app was started from the list: keep showing it while the app
    /// opens over us, and close it once we are fully hidden.
    close_when_hidden: bool,
    slide: Option<Slide>,
    query: String,
    focused: bool,
    /// Indexes into the app records matching `query`.
    results: Vec<usize>,
    results_gen: Option<u64>,
    settings: Vec<&'static SettingsPage>,
    available: Option<HashSet<&'static str>>,
    contacts: Vec<Contact>,
    contacts_for: Option<String>,
    /// The query last handed to the lookup thread.
    asked: Option<String>,
    permission: Permission,
    /// Check whether the permission was turned on elsewhere (in Settings).
    recheck: bool,
    scroller: Scroller,
    metrics: Option<(DrawerMetrics, (i32, i32), Insets, u32)>,
    pressed: Option<Target>,
    press: LongPress,
    /// The app (index into the shown results) a long-press would pick up.
    press_at: Option<(usize, f32, f32)>,
    /// Slide lengths times this (0: no slide).
    speed: f32,
    glow: bool,
    density: f32,
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

impl Drawer {
    pub fn new(density: f32) -> Drawer {
        Drawer {
            shown: 0.0,
            slide: None,
            query: String::new(),
            focused: false,
            results: Vec::new(),
            results_gen: None,
            settings: Vec::new(),
            available: None,
            contacts: Vec::new(),
            contacts_for: None,
            asked: None,
            permission: Permission::Unknown,
            recheck: false,
            scroller: Scroller::new(8.0 * density, density),
            close_when_hidden: false,
            metrics: None,
            pressed: None,
            press: LongPress::new(LONG_PRESS, 12.0 * density),
            press_at: None,
            speed: 1.0,
            glow: true,
            density,
        }
    }

    fn progress(&self, now: Instant) -> f32 {
        match self.slide {
            Some(s) if now < s.start + s.dur => {
                let t = (now - s.start).as_secs_f32() / s.dur.as_secs_f32();
                s.from + (s.to - s.from) * ease_out(t)
            }
            Some(s) => s.to,
            None => self.shown,
        }
    }

    /// True when the list fully covers Home and nothing is sliding.
    pub fn covers_home(&self, now: Instant) -> bool {
        self.progress(now) >= 1.0
    }

    pub fn is_open(&self) -> bool {
        self.slide.map_or(self.shown, |s| s.to) > 0.0
    }

    pub fn animating(&self, now: Instant) -> bool {
        self.slide.is_some_and(|s| now < s.start + s.dur) || self.scroller.animating(now) || self.scroller.moved()
    }

    /// The owner's animation speed and scrolling-glow settings.
    pub fn set_style(&mut self, speed: f32, glow: bool) {
        self.speed = speed;
        self.glow = glow;
    }

    pub fn open(&mut self, now: Instant, focus: bool) {
        let from = self.progress(now);
        self.slide = Some(Slide { from, to: 1.0, start: now, dur: OPEN.mul_f32(self.speed) });
        self.focused = focus;
        self.scroller.reset();
        self.permission = Permission::Unknown;
    }

    /// An app is opening over the list: leave the list on screen until the
    /// launcher is hidden, so Home never flashes up in between.
    pub fn launched(&mut self) {
        self.close_when_hidden = true;
        self.pressed = None;
        self.press.cancel();
        self.press_at = None;
    }

    /// The launcher is fully covered. Returns true if the list closed.
    pub fn hidden(&mut self, now: Instant) -> bool {
        if !std::mem::take(&mut self.close_when_hidden) {
            return false;
        }
        self.close(now, false);
        true
    }

    /// The launcher is back in front before it was ever hidden (the app
    /// didn't open after all): keep the list as it is.
    pub fn shown_again(&mut self) {
        self.close_when_hidden = false;
    }

    /// Slide away (or vanish at once, after launching an app) and forget the search.
    pub fn close(&mut self, now: Instant, animate: bool) {
        let from = self.progress(now);
        self.slide = (animate && self.speed > 0.0).then_some(Slide { from, to: 0.0, start: now, dur: CLOSE.mul_f32(self.speed) });
        self.shown = 0.0;
        self.focused = false;
        self.pressed = None;
        self.press.cancel();
        self.press_at = None;
        self.set_query("");
    }

    pub fn set_query(&mut self, q: &str) {
        if q != self.query {
            self.query = q.to_string();
            self.results_gen = None;
            self.scroller.reset();
        }
    }

    pub fn has_query(&self) -> bool {
        !self.query.trim().is_empty()
    }

    fn update_results(&mut self, apps: &[AppRecord], generation: u64) {
        if self.results_gen == Some(generation) {
            return;
        }
        let labels: Vec<&str> = apps.iter().map(|a| a.label.as_str()).collect();
        self.results = search::rank(&labels, &self.query);
        self.settings = match &self.available {
            Some(av) => search::match_settings(&self.query, &|a| av.contains(a)),
            None => Vec::new(),
        };
        self.results_gen = Some(generation);
    }

    /// Slow lookups, done after a frame is on screen. True if a redraw is needed.
    pub fn after_frame(&mut self, app: &AndroidApp) -> bool {
        if !self.is_open() {
            return false;
        }
        let mut redraw = false;
        if self.permission == Permission::Unknown {
            self.permission = if contacts::has_permission(app) { Permission::Granted } else { Permission::Missing };
            redraw = true;
        } else if self.recheck && self.permission != Permission::Granted && contacts::has_permission(app) {
            self.permission = Permission::Granted;
            self.contacts_for = None;
            self.asked = None;
            redraw = true;
        }
        self.recheck = false;
        if !self.has_query() {
            return redraw;
        }
        // Both lookups run on their own thread; here only hand over and pick up.
        if self.available.is_none()
            && let Some(pages) = lookup::settings_pages()
        {
            self.available = Some(pages);
            self.results_gen = None;
            redraw = true;
        }
        if self.permission == Permission::Granted {
            if let Some((q, found)) = lookup::take_contacts()
                && q == self.query
            {
                self.contacts = found;
                self.contacts_for = Some(q);
                redraw = true;
            }
            if self.contacts_for.as_deref() != Some(self.query.as_str()) && self.asked.as_deref() != Some(self.query.as_str()) {
                lookup::want_contacts(&self.query, MAX_CONTACTS);
                self.asked = Some(self.query.clone());
            }
        }
        redraw
    }

    /// Android answered the contacts question.
    pub fn permission_answer(&mut self, app: &AndroidApp, granted: bool) {
        self.permission = if granted {
            Permission::Granted
        } else {
            Permission::Refused { can_ask: contacts::can_ask_again(app) }
        };
        self.contacts_for = None;
        self.asked = None;
    }

    /// Back on screen (from Settings, say): see if the permission was turned
    /// on. A refusal that just arrived is kept, not reset.
    pub fn recheck_permission(&mut self) {
        self.recheck = true;
    }

    /// Android wants memory: forget search results, contacts and the list of
    /// settings pages. All of it is looked up again when next needed.
    pub fn trim(&mut self) {
        self.results = Vec::new();
        self.results_gen = None;
        self.contacts = Vec::new();
        self.contacts_for = None;
        self.asked = None;
        self.available = None;
        self.settings = Vec::new();
        self.metrics = None;
    }

    /// Enter on the keyboard: the best app match, else the best settings page.
    pub fn first_match(&self, apps: &[AppRecord]) -> DrawerAction {
        if !self.has_query() {
            return DrawerAction::None;
        }
        if let Some(&i) = self.results.first() {
            return DrawerAction::Launch(apps[i].key.clone(), None);
        }
        self.settings.first().map_or(DrawerAction::None, |p| DrawerAction::OpenSettings(p.action))
    }

    fn rows(&self) -> Vec<Row> {
        if !self.has_query() {
            return Vec::new();
        }
        let mut rows: Vec<Row> = (0..self.settings.len()).map(Row::Settings).collect();
        if self.permission == Permission::Granted {
            rows.extend((0..self.contacts.len()).map(Row::Contact));
        } else {
            rows.push(Row::ContactsPrompt);
        }
        rows
    }

    fn row_h(&self) -> f32 {
        56.0 * self.density
    }

    /// The section title's height ("ON THIS PHONE" and its line).
    fn title_h(&self) -> f32 {
        28.0 * self.density
    }

    /// Below the grid, in list coordinates (before scrolling): where the grid
    /// ends, where the result rows start, their total height, and the end.
    fn extras_layout(&self, m: &DrawerMetrics) -> (f32, f32, f32, f32) {
        let d = self.density;
        let grid_rows = self.results.len().div_ceil(m.cols);
        let grid_end = m.pad_top + grid_rows as f32 * m.row_h;
        let no_match = if self.has_query() && self.results.is_empty() { 36.0 * d } else { 0.0 };
        let rows_top = grid_end + no_match + 20.0 * d + self.title_h();
        let rows_h = self.rows().len() as f32 * self.row_h();
        (grid_end, rows_top, rows_h, rows_top + rows_h + 16.0 * d)
    }

    fn metrics_for(&mut self, screen: (i32, i32), insets: Insets, icon: u32) -> DrawerMetrics {
        match self.metrics {
            Some((m, s, i, ic)) if s == screen && i == insets && ic == icon => m,
            _ => {
                let m = DrawerMetrics::new(screen.0 as f32, screen.1 as f32, self.density, insets, icon as f32);
                self.metrics = Some((m, screen, insets, icon));
                m
            }
        }
    }

    fn update_bounds(&mut self, m: &DrawerMetrics) {
        let rows = self.results.len().div_ceil(m.cols);
        let extra = if self.has_query() { self.extras_layout(m).3 - (m.pad_top + rows as f32 * m.row_h) } else { 0.0 };
        let content = m.content_height(rows, extra);
        self.scroller.set_bounds(content - m.visible_height());
    }

    fn inside(r: (f32, f32, f32, f32), x: f32, y: f32) -> bool {
        x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
    }

    fn clear_rect(&self, m: &DrawerMetrics) -> (f32, f32, f32, f32) {
        let s = 44.0 * self.density;
        (m.field.0 + m.field.2 - s, m.field.1, s, s)
    }

    fn target_at(&self, x: f32, y: f32, now: Instant) -> Option<Target> {
        let (m, ..) = self.metrics?;
        if self.has_query() && Self::inside(self.clear_rect(&m), x, y) {
            return Some(Target::Clear);
        }
        if Self::inside(m.field, x, y) {
            return Some(Target::Field);
        }
        if Self::inside(m.home_bar, x, y) {
            return Some(Target::HomeBar);
        }
        let scroll = self.scroller.offset(now);
        if let Some(i) = m.hit_cell(x, y, scroll, self.results.len()) {
            return Some(Target::App(i));
        }
        if y < m.list_top {
            return None;
        }
        let (_, rows_top, rows_h, _) = self.extras_layout(&m);
        let ly = y - m.list_top + scroll - rows_top;
        let side = 12.0 * self.density + m.list_left;
        if ly >= 0.0 && ly < rows_h && x >= side && x < m.screen_w - side {
            return self.rows().get((ly / self.row_h()) as usize).map(|&r| Target::Row(r));
        }
        None
    }

    pub fn touch(&mut self, t: Touch, apps: &[AppRecord]) -> DrawerAction {
        if self.metrics.is_none() || !self.is_open() {
            return DrawerAction::None;
        }
        match t.kind {
            TouchKind::Down => {
                // A touch that catches a fling stops it; it never long-presses.
                let flinging = self.scroller.animating(t.t);
                self.pressed = self.target_at(t.x, t.y, t.t);
                self.scroller.touch_down(t.x, t.y, t.t);
                match self.pressed {
                    Some(Target::App(i)) if !flinging => {
                        self.press.down(t.x, t.y, t.t);
                        self.press_at = Some((i, t.x, t.y));
                    }
                    _ => self.press.cancel(),
                }
                DrawerAction::None
            }
            TouchKind::Move => {
                self.scroller.touch_move(t.x, t.y, t.t);
                self.press.moved(t.x, t.y);
                if self.scroller.moved() {
                    self.pressed = None;
                    self.press.cancel();
                }
                DrawerAction::None
            }
            TouchKind::Cancel => {
                self.press.cancel();
                self.scroller.touch_cancel(t.t);
                self.pressed = None;
                DrawerAction::None
            }
            TouchKind::Up => {
                self.press.up();
                let pressed = self.pressed.take();
                let gesture = self.scroller.touch_up(t.x, t.y, t.t);
                if let (ListGesture::Scroll, Some((px, ms))) = (gesture, self.scroller.glide()) {
                    log::info!("glide {px:.0} px over {ms:.0} ms");
                }
                match gesture {
                    ListGesture::PullDown { dy } if dy > PULL_CLOSE_DP * self.density => DrawerAction::Close,
                    ListGesture::Tap { x, y } if pressed.is_some() && pressed == self.target_at(x, y, t.t) => {
                        self.tap(pressed.unwrap(), apps, t.t)
                    }
                    _ => DrawerAction::None,
                }
            }
        }
    }

    /// A long-press on an app taking hold: the app, its icon's place on
    /// screen, and where the finger is.
    pub fn tick(&mut self, now: Instant, apps: &[AppRecord]) -> Option<(AppKey, (f32, f32, f32, f32), (f32, f32))> {
        if !self.press.fire(now) {
            return None;
        }
        let (i, x, y) = self.press_at.take()?;
        let (m, ..) = self.metrics?;
        let key = apps.get(*self.results.get(i)?)?.key.clone();
        let rect = m.icon_rect(i, self.scroller.offset(now));
        self.scroller.touch_cancel(now);
        self.pressed = None;
        Some((key, rect, (x, y)))
    }

    pub fn next_wake(&self, now: Instant) -> Option<Duration> {
        self.press.next_wake(now)
    }

    fn tap(&mut self, target: Target, apps: &[AppRecord], now: Instant) -> DrawerAction {
        match target {
            Target::Field => {
                self.focused = true;
                DrawerAction::ShowKeyboard
            }
            Target::Clear => {
                self.set_query("");
                DrawerAction::ClearText
            }
            Target::HomeBar => DrawerAction::Close,
            Target::App(i) => {
                let at = self.metrics.map(|(m, ..)| m.icon_rect(i, self.scroller.offset(now)));
                self.results.get(i).map_or(DrawerAction::None, |&a| DrawerAction::Launch(apps[a].key.clone(), at))
            }
            Target::Row(Row::Settings(i)) => self.settings.get(i).map_or(DrawerAction::None, |p| DrawerAction::OpenSettings(p.action)),
            Target::Row(Row::Contact(i)) => self.contacts.get(i).map_or(DrawerAction::None, |c| DrawerAction::OpenContact(c.clone())),
            Target::Row(Row::ContactsPrompt) => match self.permission {
                Permission::Refused { can_ask: false } => DrawerAction::OpenAppDetails,
                _ => DrawerAction::AskContacts,
            },
        }
    }

    /// Build the list's part of the frame. Returns true while anything moves.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(&mut self, gl: &crate::gpu::Gpu, r: &mut Renderer, batch: &mut Batch, icons: &mut Icons, apps: (&[AppRecord], u64), dots: Option<&HashSet<String>>, screen: (i32, i32), insets: Insets, now: Instant) -> bool {
        let p = self.progress(now);
        if let Some(s) = self.slide
            && now >= s.start + s.dur
        {
            self.shown = s.to;
            self.slide = None;
        }
        if p <= 0.0 {
            return self.animating(now);
        }
        let (records, generation) = apps;
        self.update_results(records, generation);
        let m = self.metrics_for(screen, insets, icons.size());
        self.update_bounds(&m);
        let d = self.density;
        let fade = p;
        let lift = (1.0 - p) * 0.15 * m.screen_h;
        let scroll = self.scroller.offset(now);
        let (sw, sh) = (m.screen_w, m.screen_h);
        let white = Rgba::hex(WHITE).with_alpha(fade);
        let accent = Rgba::hex(holo::accent()).with_alpha(fade);
        let black = Rgba::hex(BLACK).with_alpha(fade);

        batch.rect(Rect::new(0.0, 0.0, sw, sh), black, 0.0);

        // The grid: only rows that are at least partly on screen.
        let label_em = 13.0 * d;
        let label_ascent = r.ascent(label_em);
        let label_max = m.cell_w - 8.0 * d;
        let top = scroll - m.pad_top;
        let first_row = (top / m.row_h).floor().max(0.0) as usize;
        let last_row = ((top + m.home_bar.1 - m.list_top - lift) / m.row_h).floor().max(0.0) as usize;
        let start = first_row * m.cols;
        let end = ((last_row + 1) * m.cols).min(self.results.len());
        for slot in start..end {
            let rec = &records[self.results[slot]];
            let (ix, iy, is, _) = m.icon_rect(slot, scroll);
            let iy = iy + lift;
            let pressed = self.pressed == Some(Target::App(slot));
            icons.draw(gl, r, batch, &rec.key, (ix, iy, is), pressed, fade);
            if dots.is_some_and(|d| d.contains(&rec.key.package)) {
                holo::dot(batch, ix, iy, is, d);
            }
            if !rec.label.is_empty() {
                let lw = r.measure(&rec.label, label_em, label_max, Weight::Regular);
                let baseline = iy + is + m.label_gap + label_ascent;
                r.text(gl, batch, &rec.label, ix + is / 2.0 - lw / 2.0, baseline, label_em, label_max, white, Weight::Regular);
            }
        }

        // Below the grid when searching: no-match line, then ON THIS PHONE.
        if self.has_query() {
            let (grid_end, rows_top, rows_h, _) = self.extras_layout(&m);
            let y0 = m.list_top - scroll + lift;
            let left = m.list_left + 12.0 * d;
            let width = sw - 2.0 * left;
            let quoted = format!("\u{201C}{}\u{201D}", self.query.trim());
            if self.results.is_empty() {
                let text = format!("No apps called {quoted}");
                let em = 16.0 * d;
                r.text(gl, batch, &text, left, y0 + grid_end + 4.0 * d + r.ascent(em), em, width, Rgba::hex(holo::QUIET).with_alpha(fade), Weight::Light);
            }
            let title_bottom = y0 + rows_top;
            let em = 13.0 * d;
            r.text_spaced(gl, batch, "ON THIS PHONE", left, title_bottom - 7.0 * d, em, 0.6 * d, width, accent, Weight::Bold);
            batch.rect(Rect::new(left, title_bottom - 1.0 * d, width, 1.0 * d), accent, 0.0);
            let rows = self.rows();
            let row_em = 17.0 * d;
            let row_ascent = r.ascent(row_em);
            for (i, row) in rows.iter().enumerate() {
                let ry = title_bottom + i as f32 * self.row_h();
                let pressed = self.pressed == Some(Target::Row(*row));
                if pressed {
                    batch.rect(Rect::new(left, ry, width, self.row_h()), accent.with_alpha(0.25 * fade), 0.0);
                }
                batch.rect(Rect::new(left, ry + self.row_h() - 1.0 * d, width, 1.0 * d), Rgba::hex(holo::ROW_LINE).with_alpha(fade), 0.0);
                let baseline = ry + self.row_h() / 2.0 + row_ascent / 2.0 - 1.0 * d;
                let tx = left + 4.0 * d;
                let (text, kind) = match *row {
                    Row::Settings(s) => (self.settings[s].label.to_string(), "SETTINGS"),
                    Row::Contact(c) => (self.contacts[c].name.clone(), "CONTACT"),
                    Row::ContactsPrompt => (
                        match self.permission {
                            Permission::Refused { can_ask: true } => "Contacts are off. Tap to allow.".to_string(),
                            Permission::Refused { can_ask: false } => "Contacts are off. Tap for Settings.".to_string(),
                            _ => format!("Search contacts for {quoted}"),
                        },
                        "",
                    ),
                };
                let kind_em = 11.0 * d;
                let kind_w = if kind.is_empty() { 0.0 } else { r.measure_spaced(kind, kind_em, 0.6 * d, Weight::Medium) };
                r.text(gl, batch, &text, tx, baseline, row_em, width - kind_w - 20.0 * d, white, Weight::Light);
                if !kind.is_empty() {
                    let kx = left + width - kind_w - 4.0 * d;
                    r.text_spaced(gl, batch, kind, kx, baseline, kind_em, 0.6 * d, kind_w + 1.0, Rgba::hex(holo::PLACEHOLDER).with_alpha(fade), Weight::Medium);
                }
            }
            let _ = rows_h;
        }

        // The Holo glow at whichever end of the list is being pushed past.
        let over = self.scroller.overscroll();
        if self.glow && over != 0.0 {
            let strength = (over.abs() / (160.0 * d)).min(1.0);
            let y = if over < 0.0 { m.list_top } else { m.home_bar.1 };
            let (gx, gw) = (m.screen_w * 0.15, m.screen_w * 0.7);
            batch.glow(Rect::new(gx, y, gw, 1.0), Rgba::hex(holo::accent()).with_alpha(0.55 * strength * fade), 0.0, 28.0 * d * (0.5 + strength));
        }

        // Cover whatever scrolled up behind the header and field, and down
        // behind the HOME bar.
        batch.rect(Rect::new(0.0, 0.0, sw, m.list_top + lift), black, 0.0);
        let (hx, hy, hw, hh) = m.home_bar;
        batch.rect(Rect::new(hx, hy + lift, hw, sh - hy), black, 0.0);

        // Header: APPS, with the accent bar under it.
        let (hdx, hdy, hdw, hdh) = m.header;
        let hdy = hdy + lift;
        let em = 14.0 * d;
        let tw = r.measure_spaced("APPS", em, 0.6 * d, Weight::Medium);
        r.text_spaced(gl, batch, "APPS", hdx + (hdw - tw) / 2.0, hdy + (hdh - 4.0 * d) / 2.0 + r.ascent(em) / 2.0, em, 0.6 * d, hdw, white, Weight::Medium);
        batch.rect(Rect::new(hdx, hdy + hdh - 4.0 * d, hdw, 4.0 * d), accent, 0.0);
        batch.rect(Rect::new(0.0, hdy + hdh, sw, 1.0 * d), Rgba::hex(holo::DIVIDER).with_alpha(fade), 0.0);

        // Search field: magnifier, text, caret, clear, accent underline.
        let (fx, fy, fw, fh) = m.field;
        let fy = fy + lift;
        let quiet = Rgba::hex(holo::PLACEHOLDER).with_alpha(fade);
        holo::magnifier(batch, fx + 11.0 * d, fy + fh / 2.0, d, quiet);
        let em = 17.0 * d;
        let tx = fx + 22.0 * d + 10.0 * d;
        let baseline = fy + fh / 2.0 + r.ascent(em) / 2.0 - 1.0 * d;
        let text_max = fx + fw - tx - 48.0 * d;
        let typed_w = if self.query.is_empty() {
            r.text(gl, batch, "Search apps", tx, baseline, em, text_max, quiet, Weight::Light);
            0.0
        } else {
            r.text(gl, batch, &self.query, tx, baseline, em, text_max, white, Weight::Light)
        };
        if self.focused {
            let ch = 22.0 * d;
            batch.rect(Rect::new(tx + typed_w + 1.0 * d, fy + (fh - ch) / 2.0, 2.0 * d, ch), accent, 0.0);
        }
        if self.has_query() {
            let (cx, _, cw, ch) = self.clear_rect(&m);
            let em = 22.0 * d;
            let xw = r.measure("\u{00D7}", em, cw, Weight::Light);
            let alpha = if self.pressed == Some(Target::Clear) { 0.5 } else { 1.0 };
            r.text(gl, batch, "\u{00D7}", cx + (cw - xw) / 2.0, fy + ch / 2.0 + r.ascent(em) / 2.0 - 1.0 * d, em, cw, quiet.with_alpha(fade * alpha), Weight::Light);
        }
        batch.rect(Rect::new(fx, fy + fh - 2.0 * d, fw, 2.0 * d), accent, 0.0);

        // HOME bar.
        let hy = hy + lift;
        let pressed = self.pressed == Some(Target::HomeBar);
        if pressed {
            batch.rect(Rect::new(hx, hy, hw, hh), accent.with_alpha(0.25 * fade), 0.0);
        }
        batch.rect(Rect::new(hx, hy, hw, 1.0 * d), Rgba::hex(holo::DIVIDER).with_alpha(fade), 0.0);
        let em = 14.0 * d;
        let tw = r.measure_spaced("HOME", em, 0.6 * d, Weight::Medium);
        r.text_spaced(gl, batch, "HOME", hx + (hw - tw) / 2.0, hy + hh / 2.0 + r.ascent(em) / 2.0 - 1.0 * d, em, 0.6 * d, hw, white, Weight::Medium);

        self.animating(now)
    }
}
