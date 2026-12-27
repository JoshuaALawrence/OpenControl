//! What the tools do on the automation thread: look at a window, act on it, wait for it.
//!
//! Every path that reads or touches a window goes through the checks here, so batched
//! and single actions obey the same blocklist and stop rules.
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use image::RgbaImage;
use windows::Win32::Foundation::HWND;

use crate::blocklist::{BLOCKED_MSG, allow, blocks};
use crate::capture::{self, Bitmap, desktop};
use crate::tree::{self, Snapshot};
use crate::uia::{self, Query};
use crate::{input, interrupt, mirror, winutil};

pub const MAX_ELEMENTS: usize = 400;
pub const MAX_DEPTH: usize = 60;
pub const JPEG_QUALITY: u8 = 82;

/// What `observe` returns and how.
#[derive(Clone)]
pub struct Look {
    pub tree: bool,
    pub image: bool,
    pub marks: bool,
    pub activate: bool,
    /// Answer with what differs from the previous look at the same window.
    pub changes_only: bool,
    pub detailed: bool,
    pub include_offscreen: bool,
    pub max_elements: usize,
    pub max_dimension: Option<u32>,
}

impl Default for Look {
    fn default() -> Self {
        Look {
            tree: true,
            image: true,
            marks: true,
            activate: true,
            changes_only: false,
            detailed: false,
            include_offscreen: false,
            max_elements: MAX_ELEMENTS,
            max_dimension: None,
        }
    }
}

impl Look {
    fn tree_options(&self) -> tree::Options {
        tree::Options {
            max_elements: self.max_elements,
            max_depth: MAX_DEPTH,
            detailed: self.detailed,
            include_offscreen: self.include_offscreen,
        }
    }
}

#[derive(Default, Debug)]
pub struct Seen {
    pub text: String,
    /// Base64 data and mime type.
    pub image: Option<(String, String)>,
}

/// The window a tool should work on: open and not blocked.
pub fn target(handle: Option<i64>) -> Result<HWND, String> {
    let hwnd = match handle {
        Some(h) => winutil::hwnd_from_id(h),
        None => winutil::foreground_window().ok_or("no foreground window")?,
    };
    if !winutil::is_window(hwnd) {
        return Err("window is not open".into());
    }
    allow(hwnd)?;
    Ok(hwnd)
}

struct LastImage {
    hash: u64,
    view: desktop::ViewState,
    max_dimension: Option<u32>,
    marks: Vec<(i64, i32, i32, i32, i32)>,
    /// Encoded, as it was sent.
    data: (String, String),
}

thread_local! {
    static LAST_IMAGE: RefCell<HashMap<i64, LastImage>> = RefCell::new(HashMap::new());
}

/// Screenshot and controls of one window in a single answer.
pub fn observe(hwnd: HWND, look: &Look) -> Result<Seen, String> {
    let mut notes = String::new();
    if look.activate && !winutil::activate(hwnd) {
        notes.push_str("note: Windows did not let this window come to the front\n");
    }
    let snap = if look.tree {
        match tree::snapshot(Some(hwnd), &look.tree_options()) {
            Ok(s) => Some(s),
            // A picture still helps when the app exposes no controls.
            Err(e) if look.image && e != BLOCKED_MSG => {
                notes.push_str(&format!("note: no controls available: {e}\n"));
                None
            }
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    mirror::watch(hwnd);
    render(hwnd, look, snap, notes)
}

/// The controls of every open window. Only for callers without a blocklist.
pub fn desktop_tree(look: &Look) -> Result<String, String> {
    let snap = tree::snapshot(None, &look.tree_options())?;
    let text = describe(&snap, look.changes_only);
    snap.remember();
    Ok(text)
}

fn render(
    hwnd: HWND,
    look: &Look,
    snap: Option<Snapshot>,
    mut text: String,
) -> Result<Seen, String> {
    let mut image = None;
    if look.image {
        allow(hwnd)?;
        let bm = capture_with_popups(hwnd)?;
        let hash = pixel_hash(&bm);
        let id = winutil::id_from_hwnd(hwnd);
        let known = LAST_IMAGE.with(|l| {
            l.borrow()
                .get(&id)
                .filter(|i| look.changes_only && i.hash == hash)
                .map(|i| i.view)
        });
        if let Some(v) = known {
            desktop::set_view(v.offset_x, v.offset_y, v.scale);
            text.push_str("image: identical to the previous one of this window, not repeated\n");
        } else {
            let marks = || boxes(snap.as_ref(), look);
            // An unchanged picture with the same boxes needs no second encoding.
            image = LAST_IMAGE.with(|l| {
                let l = l.borrow();
                let i = l.get(&id).filter(|i| {
                    i.hash == hash
                        && i.max_dimension == look.max_dimension
                        && (i.view.offset_x, i.view.offset_y) == (bm.origin_x, bm.origin_y)
                })?;
                desktop::set_view(i.view.offset_x, i.view.offset_y, i.view.scale);
                (i.marks == marks()).then(|| i.data.clone())
            });
        }
        if known.is_none() && image.is_none() {
            let (mut img, scale) = shrink(&bm, look.max_dimension)?;
            desktop::set_view(bm.origin_x, bm.origin_y, scale);
            let marks = boxes(snap.as_ref(), look);
            desktop::annotate_marks(&mut img, &marks);
            let data = desktop::encode(&img, "jpeg", JPEG_QUALITY)?;
            image = Some(data.clone());
            LAST_IMAGE.with(|l| {
                let mut l = l.borrow_mut();
                if l.len() >= 16 {
                    l.clear();
                }
                let view = desktop::view();
                l.insert(
                    id,
                    LastImage {
                        hash,
                        view,
                        max_dimension: look.max_dimension,
                        marks,
                        data,
                    },
                );
            });
        }
    }
    if let Some(s) = snap {
        text.push_str(&describe(&s, look.changes_only));
        s.remember();
    }
    Ok(Seen { text, image })
}

/// Snapshot as text, with positions in the coordinates `click` takes.
fn describe(s: &Snapshot, changes_only: bool) -> String {
    let mut out = String::new();
    if let Some(f) = &s.focused {
        out.push_str(&format!("focused: {f}\n"));
    }
    if let Some(t) = &s.selected_text {
        out.push_str(&format!("selected_text: {t}\n"));
    }
    if let Some(t) = &s.document_text {
        out.push_str(&format!("document_text:\n{t}\n"));
    }
    match s.changes(desktop::from_screen).filter(|_| changes_only) {
        Some(diff) => out.push_str(&format!("changes since the last look:\n{diff}")),
        None => out.push_str(&format!(
            "{} elements\n{}",
            s.shown.len(),
            s.tree(desktop::from_screen)
        )),
    }
    out
}

fn boxes(s: Option<&Snapshot>, look: &Look) -> Vec<(i64, i32, i32, i32, i32)> {
    s.filter(|_| look.marks).map_or(Vec::new(), marks_in_view)
}

fn marks_in_view(s: &Snapshot) -> Vec<(i64, i32, i32, i32, i32)> {
    s.marks()
        .into_iter()
        .map(|(i, l, t, w, h)| {
            let (x, y) = desktop::from_screen(l, t);
            let (r, b) = desktop::from_screen(l + w, t + h);
            (i, x, y, r - x, b - y)
        })
        .collect()
}

/// Shrink a capture to what vision models read without scaling it again themselves.
pub fn shrink(bm: &Bitmap, max_dimension: Option<u32>) -> Result<(RgbaImage, f64), String> {
    let img = desktop::bitmap_to_image(bm).ok_or("failed to wrap pixels")?;
    Ok(match max_dimension {
        None => {
            desktop::scale_for_model(img, desktop::MODEL_MAX_DIM, Some(desktop::MODEL_MAX_TOKENS))
        }
        Some(d) => desktop::scale_to(img, d),
    })
}

fn pixel_hash(bm: &Bitmap) -> u64 {
    let seed = (bm.width as u64) << 32 | bm.height as u64;
    bm.rgba.as_chunks::<8>().0.iter().fold(seed, |h, c| {
        let word = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
        (h ^ word)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(29)
    })
}

/// Menus, dropdowns and dialogs are separate windows that a window capture leaves out.
/// Paint them where they are on screen.
fn capture_with_popups(hwnd: HWND) -> Result<Bitmap, String> {
    let base = capture::capture_window(hwnd)?;
    let pid = winutil::window_pid(hwnd);
    // Listed bottom to top, which is the order to paint them in.
    let layers: Vec<Bitmap> = winutil::transient_popups(hwnd)
        .into_iter()
        .filter(|&p| winutil::window_pid(p) == pid && !blocks(p) && !winutil::is_hung(p))
        .filter_map(|p| capture::capture_window_gdi(p).ok())
        .collect();
    if layers.is_empty() {
        return Ok(base);
    }
    Ok(compose(base, &layers))
}

fn compose(base: Bitmap, layers: &[Bitmap]) -> Bitmap {
    let all = || std::iter::once(&base).chain(layers);
    let left = all().map(|b| b.origin_x).min().unwrap_or(0);
    let top = all().map(|b| b.origin_y).min().unwrap_or(0);
    let right = all().map(|b| b.origin_x + b.width).max().unwrap_or(0);
    let bottom = all().map(|b| b.origin_y + b.height).max().unwrap_or(0);
    let (w, h) = ((right - left) as usize, (bottom - top) as usize);
    let mut rgba = [0, 0, 0, 255].repeat(w * h);
    for b in all() {
        let (x, y) = ((b.origin_x - left) as usize, (b.origin_y - top) as usize);
        let row = b.width as usize * 4;
        for (i, line) in b.rgba.chunks_exact(row).enumerate() {
            let at = ((y + i) * w + x) * 4;
            rgba[at..at + row].copy_from_slice(line);
        }
    }
    Bitmap {
        rgba,
        width: w as i32,
        height: h as i32,
        origin_x: left,
        origin_y: top,
    }
}

// ---- checked input ---------------------------------------------------------

/// Refuse a screen point that would hit a blocked window.
pub fn allow_point(x: i32, y: i32) -> Result<(), String> {
    winutil::window_at_point(x, y).map_or(Ok(()), allow)
}

/// Windows silently drops input for apps that run with higher rights.
fn allow_input(hwnd: Option<HWND>) -> Result<(), String> {
    let Some(h) = hwnd else { return Ok(()) };
    allow(h)?;
    if winutil::is_elevated_above_us(winutil::window_pid(h)) {
        return Err(
            "that app runs as administrator and Windows blocks input to it from \
                    OpenControl; ask the user to do this step or to run OpenControl as \
                    administrator"
                .into(),
        );
    }
    Ok(())
}

fn allow_mouse(x: i32, y: i32) -> Result<(), String> {
    allow_input(winutil::window_at_point(x, y))
}

/// Refuse to look at or use the keyboard focus while a blocked window has it.
pub fn allow_keys() -> Result<(), String> {
    allow_input(winutil::foreground_window())
}

pub fn click_at(x: i32, y: i32, button: &str, clicks: u32) -> Result<(), String> {
    allow_mouse(x, y)?;
    input::click(x, y, button, clicks)
}

pub fn drag(from: (i32, i32), to: (i32, i32), button: &str) -> Result<(), String> {
    allow_mouse(from.0, from.1)?;
    allow_mouse(to.0, to.1)?;
    input::drag(from, to, button)
}

pub fn scroll(x: i32, y: i32, dx: i32, dy: i32) -> Result<(), String> {
    allow_mouse(x, y)?;
    input::scroll(x, y, dx, dy)
}

pub fn move_to(x: i32, y: i32) -> Result<(), String> {
    allow_mouse(x, y)?;
    input::move_smooth(x, y)
}

pub fn mouse_button(action: &str, button: &str, at: Option<(i32, i32)>) -> Result<(), String> {
    let (x, y) = at.unwrap_or_else(desktop::cursor_pos);
    // Letting go is always allowed, so a button can never stay stuck.
    if !action.eq_ignore_ascii_case("up") || at.is_some() {
        allow_mouse(x, y)?;
    }
    input::mouse_button(action, button, at)
}

pub fn press(chord: &str) -> Result<(), String> {
    allow_keys()?;
    input::press_chord(chord)
}

pub fn hold(keys: &[String], seconds: f64) -> Result<(), String> {
    allow_keys()?;
    input::hold_keys(keys, seconds)
}

/// Type in short runs, looking at the focused window before each one.
pub fn type_text(text: &str, per_key_delay_ms: u64) -> Result<(), String> {
    const RUN: usize = 200;
    let mut rest = text;
    while !rest.is_empty() {
        allow_keys()?;
        let end = rest.char_indices().nth(RUN).map_or(rest.len(), |(i, _)| i);
        // Keep a line break in one piece.
        let end = if rest[end..].starts_with('\n') && rest[..end].ends_with('\r') {
            end + 1
        } else {
            end
        };
        input::type_text_paced(&rest[..end], per_key_delay_ms)?;
        rest = &rest[end..];
    }
    Ok(())
}

/// Click a control with the real mouse, after checking that the click will reach it.
pub fn click_element(index: usize, button: &str, clicks: u32) -> Result<String, String> {
    let plain = clicks == 1 && button.eq_ignore_ascii_case("left");
    let Some((x, y)) = uia::prepare_click(index)? else {
        if !plain {
            return Err(format!("element [{index}] is not visible on screen"));
        }
        return Ok(format!(
            "{} It is not visible on screen, so no mouse was used.",
            uia::default_action(index)?
        ));
    };
    let home = uia::window_of(index)
        .filter(|&h| h != 0)
        .map(winutil::hwnd_from_id);
    let reaches = |x, y| match (home, winutil::window_at_point(x, y)) {
        (Some(h), Some(at)) => at == h || winutil::window_pid(at) == winutil::window_pid(h),
        _ => true,
    };
    if let Some(h) = home.filter(|_| !reaches(x, y)) {
        winutil::activate(h);
        if !reaches(x, y) {
            allow_point(x, y)?;
            if !plain {
                return Err(format!("element [{index}] is covered by another window"));
            }
            return Ok(format!(
                "{} Another window covers it, so no mouse was used.",
                uia::default_action(index)?
            ));
        }
    }
    click_at(x, y, button, clicks)?;
    let (ix, iy) = desktop::from_screen(x, y);
    Ok(format!("Clicked element [{index}] at ({ix},{iy})."))
}

pub fn invoke_element(index: usize, action: &str) -> Result<String, String> {
    match action.trim().to_ascii_lowercase().as_str() {
        "" | "auto" | "invoke" | "click" => uia::default_action(index),
        _ => uia::perform_secondary(index, action),
    }
}

// ---- waiting ---------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct Condition {
    /// Lowercase substring of a control's name or value.
    pub text: Option<String>,
    pub control_type: Option<String>,
    /// Lowercase substring of a window title.
    pub window_title: Option<String>,
    /// Wait until it is no longer there.
    pub gone: bool,
    /// Also read the pixels, for apps that draw their own text.
    pub ocr: bool,
}

impl Condition {
    fn is_empty(&self) -> bool {
        self.text.is_none() && self.control_type.is_none() && self.window_title.is_none()
    }

    pub fn describe(&self) -> String {
        let mut what = Vec::new();
        if let Some(t) = &self.window_title {
            what.push(format!("window \"{t}\""));
        }
        if let Some(t) = &self.control_type {
            what.push(t.clone());
        }
        if let Some(t) = &self.text {
            what.push(format!("\"{t}\""));
        }
        if what.is_empty() {
            return "the window to stop changing".into();
        }
        format!(
            "{}{}",
            what.join(" "),
            if self.gone { " to go away" } else { "" }
        )
    }
}

pub fn open_windows() -> Vec<HWND> {
    winutil::enum_top_level()
        .into_iter()
        .filter(|&h| !blocks(h))
        .collect()
}

fn window_line(h: HWND) -> String {
    format!(
        "{} \"{}\"",
        winutil::id_from_hwnd(h),
        winutil::window_title(h).unwrap_or_default()
    )
}

/// Where a condition holds right now, as text for the agent.
fn check(cond: &Condition, handle: Option<i64>) -> Result<Option<String>, String> {
    if let Some(title) = &cond.window_title {
        return Ok(open_windows()
            .into_iter()
            .find(|&h| winutil::window_title(h).is_some_and(|t| t.to_lowercase().contains(title)))
            .map(|h| format!("window {}", window_line(h))));
    }
    let hwnd = target(handle)?;
    let kind = Query::new(None, cond.control_type.as_deref());
    let opts = Look::default().tree_options();
    let hit = match tree::read(Some(hwnd), &opts) {
        Ok((nodes, _)) => nodes.into_iter().find(|n| {
            kind.matches(n)
                && cond.text.as_deref().is_none_or(|t| {
                    n.name.to_lowercase().contains(t) || n.value.to_lowercase().contains(t)
                })
        }),
        Err(e) if cond.ocr && e != BLOCKED_MSG => None,
        Err(e) => return Err(e),
    };
    if let Some(n) = hit {
        let id = winutil::id_from_hwnd(hwnd);
        uia::new_look();
        return Ok(Some(format!(
            "[{}] {}",
            uia::register(id, &n),
            tree::describe(&n, false)
        )));
    }
    if let Some(text) = cond.text.as_ref().filter(|_| cond.ocr) {
        let words = crate::ocr::recognize_bitmap(capture_with_popups(hwnd)?)?;
        if !crate::ocr::find_phrase(&words, text).is_empty() {
            return Ok(Some(format!("text \"{text}\" on screen (read by OCR)")));
        }
    }
    Ok(None)
}

pub struct Waited {
    pub met: bool,
    pub elapsed: Duration,
    pub what: String,
}

/// Wait until a condition holds, or until the window stops changing when it is empty.
pub fn wait_for(
    cond: &Condition,
    handle: Option<i64>,
    timeout: Duration,
) -> Result<Waited, String> {
    let started = Instant::now();
    let done = |met, what| {
        Ok(Waited {
            met,
            elapsed: started.elapsed(),
            what,
        })
    };
    if cond.is_empty() {
        let hwnd = target(handle)?;
        let (_, settled) = settle(hwnd, &Look::default(), timeout)?;
        return done(settled, cond.describe());
    }
    loop {
        interrupt::check_job()?;
        let round = Instant::now();
        let found = match check(cond, handle) {
            Ok(f) => f,
            // The window closing is what "gone" waits for.
            Err(_)
                if cond.gone
                    && handle.is_some_and(|h| !winutil::is_window(winutil::hwnd_from_id(h))) =>
            {
                None
            }
            Err(e) if started.elapsed() >= timeout || e == BLOCKED_MSG => return Err(e),
            Err(_) => {
                interrupt::sleep(Duration::from_millis(200))?;
                continue;
            }
        };
        if found.is_some() != cond.gone {
            return done(true, found.unwrap_or_else(|| cond.describe()));
        }
        if started.elapsed() >= timeout {
            return done(false, cond.describe());
        }
        // Never spend more than half the time asking the app.
        let pause = round
            .elapsed()
            .clamp(Duration::from_millis(80), Duration::from_secs(1));
        interrupt::sleep(pause.min(timeout.saturating_sub(started.elapsed())))?;
    }
}

/// Reads slower than this are confirmed by pixels, which are much cheaper to compare.
const SLOW_READ: Duration = Duration::from_millis(120);

/// How long nothing may change before a window counts as still: a few screen refreshes.
const QUIET: Duration = Duration::from_millis(50);
/// How long to wait for a first reaction.
const NO_REACTION: Duration = Duration::from_millis(120);

/// Wait until the window holds still, by its pictures and events. `None` when neither can
/// be had or something keeps moving.
fn hold_still(hwnd: HWND, limit: Duration) -> Result<Option<()>, String> {
    let started = Instant::now();
    if crate::wgc::picture(hwnd).is_err() {
        return Ok(None);
    }
    mirror::watch(hwnd);
    // An app that answers has finished what it was doing before.
    let _ = capture::check_responsive(hwnd);
    let answered = Instant::now();
    loop {
        interrupt::check_job()?;
        let Some(changed) = mirror::last_change(hwnd) else {
            return Ok(None);
        };
        let reacted = changed >= started;
        let since = changed.max(answered);
        if since.elapsed() >= if reacted { QUIET } else { NO_REACTION } {
            mirror::settled();
            return Ok(Some(()));
        }
        if started.elapsed() >= limit.min(Duration::from_millis(500)) {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(3));
    }
}

/// Read a window once it holds still. Where that cannot be told from its pictures, two
/// reads in a row have to agree or, for a slow read, the picture before and after it.
/// Returns the last look and whether it settled.
fn settle(hwnd: HWND, look: &Look, limit: Duration) -> Result<(Snapshot, bool), String> {
    let started = Instant::now();
    let opts = look.tree_options();
    if hold_still(hwnd, limit)?.is_some() {
        return Ok((tree::snapshot(Some(hwnd), &opts)?, true));
    }
    let picture = || capture_with_popups(hwnd).ok().map(|b| pixel_hash(&b));
    interrupt::sleep(Duration::from_millis(60))?;
    let before = picture();
    let reading = Instant::now();
    let mut last = tree::snapshot(Some(hwnd), &opts)?;
    if reading.elapsed() >= SLOW_READ && before.is_some() && before == picture() {
        return Ok((last, true));
    }
    loop {
        interrupt::sleep(Duration::from_millis(90))?;
        let now = tree::snapshot(Some(hwnd), &opts)?;
        let same = now.fingerprint() == last.fingerprint();
        last = now;
        if same || started.elapsed() >= limit {
            return Ok((last, same));
        }
    }
}

// ---- batches ---------------------------------------------------------------

/// What a step works on.
#[derive(Clone, Debug, Default)]
pub struct Aim {
    pub index: Option<usize>,
    pub name: Option<String>,
    pub control_type: Option<String>,
    /// Image-space point.
    pub at: Option<(i32, i32)>,
}

#[derive(Clone, Debug)]
pub enum Do {
    Click {
        button: String,
        clicks: u32,
    },
    SetValue(String),
    /// Click the control first when one is given, then type.
    Type(String),
    Keys(String),
    Invoke(String),
    Scroll {
        dx: i32,
        dy: i32,
    },
    WaitFor(Condition),
    Wait(f64),
}

#[derive(Clone, Debug)]
pub struct Step {
    pub act: Do,
    pub aim: Aim,
    /// How long to wait for the control to appear, or for the condition.
    pub timeout: Duration,
}

impl Aim {
    fn is_control(&self) -> bool {
        self.index.is_some() || self.name.is_some() || self.control_type.is_some()
    }

    /// The index of the control, waiting for it to appear and become usable.
    fn find(&self, hwnd: HWND, timeout: Duration) -> Result<usize, String> {
        if let Some(i) = self.index {
            return Ok(i);
        }
        let q = Query::new(self.name.as_deref(), self.control_type.as_deref());
        let started = Instant::now();
        loop {
            interrupt::check_job()?;
            let last_try = started.elapsed() >= timeout;
            match pick(hwnd, &q, last_try) {
                Err(e) if last_try || e == BLOCKED_MSG || !winutil::is_window(hwnd) => {
                    return Err(e);
                }
                Err(_) => interrupt::sleep(Duration::from_millis(100))?,
                Ok(i) => return Ok(i),
            }
        }
    }
}

/// The one control a name means, or an error that lists the candidates.
fn pick(hwnd: HWND, q: &Query, everywhere: bool) -> Result<usize, String> {
    let id = winutil::id_from_hwnd(hwnd);
    let mut hits = uia::find_visible(hwnd, q)?;
    if hits.is_empty() && everywhere {
        hits = uia::find_anywhere(hwnd, q)?;
    }
    uia::new_look();
    let Some(best) = hits.first() else {
        return Err("no such control in the window".into());
    };
    let grade = |n: &tree::Node| (q.rank(n), !tree::is_actionable(n));
    let top = hits.iter().map(grade).min().unwrap_or(grade(best));
    let mut same: Vec<&tree::Node> = hits.iter().filter(|n| grade(n) == top).collect();
    // A control nested in one of the same name (a list row and its cell) is one target.
    let outer = same[0];
    same.retain(|n| std::ptr::eq(*n, outer) || !inside(n.rect, outer.rect));
    if same.len() > 1 {
        let list: Vec<String> = same
            .iter()
            .take(6)
            .map(|n| format!("[{}] {}", uia::register(id, n), tree::describe(n, false)))
            .collect();
        return Err(format!(
            "{} controls match, use an index: {}",
            same.len(),
            list.join("; ")
        ));
    }
    if !same[0].enabled {
        return Err(format!("{} is disabled", tree::describe(same[0], false)));
    }
    Ok(uia::register(id, same[0]))
}

fn inside(inner: Option<tree::Rect>, outer: Option<tree::Rect>) -> bool {
    match (inner, outer) {
        (Some(i), Some(o)) => i.0 >= o.0 && i.1 >= o.1 && i.2 <= o.2 && i.3 <= o.3,
        _ => false,
    }
}

/// Real input goes to whatever is in front, so the right window has to be there.
fn bring_forward(hwnd: HWND) -> Result<(), String> {
    let in_front = || {
        winutil::foreground_window().is_some_and(|f| {
            f == hwnd || winutil::window_pid(f) == winutil::window_pid(hwnd) && !blocks(f)
        })
    };
    if in_front() || winutil::activate(hwnd) || in_front() {
        return Ok(());
    }
    Err("the window could not be brought to the front, so nothing was sent to it".into())
}

fn run_step(hwnd: HWND, step: &Step) -> Result<String, String> {
    let find = || step.aim.find(hwnd, step.timeout);
    let point = || -> Result<Option<(i32, i32)>, String> {
        if step.aim.is_control() {
            return uia::prepare_click(find()?)?
                .ok_or_else(|| "the control is not visible on screen".to_string())
                .map(Some);
        }
        Ok(step.aim.at.map(|(x, y)| desktop::to_screen(x, y)))
    };
    match &step.act {
        Do::Click { button, clicks } => {
            bring_forward(hwnd)?;
            if step.aim.is_control() {
                return click_element(find()?, button, *clicks);
            }
            let (x, y) = step.aim.at.ok_or("click needs index, name or x and y")?;
            let (sx, sy) = desktop::to_screen(x, y);
            click_at(sx, sy, button, *clicks)?;
            Ok(format!("Clicked at ({x},{y})."))
        }
        Do::SetValue(v) => {
            if !step.aim.is_control() {
                return Err("set_value needs index or name".into());
            }
            uia::set_value(find()?, v)
        }
        Do::Invoke(action) => {
            if !step.aim.is_control() {
                return Err(format!("{action} needs index or name"));
            }
            invoke_element(find()?, action)
        }
        Do::Type(text) => {
            bring_forward(hwnd)?;
            if step.aim.is_control() || step.aim.at.is_some() {
                let (x, y) = point()?.ok_or("no place to click")?;
                click_at(x, y, "left", 1)?;
                interrupt::sleep(Duration::from_millis(40))?;
            }
            type_text(text, 0)?;
            Ok(format!("Typed {} characters.", text.chars().count()))
        }
        Do::Keys(keys) => {
            bring_forward(hwnd)?;
            press(keys)?;
            Ok(format!("Pressed {keys}."))
        }
        Do::Scroll { dx, dy } => {
            bring_forward(hwnd)?;
            let (x, y) = match point()? {
                Some(p) => p,
                None => {
                    let (l, t, r, b) = winutil::window_rect(hwnd).ok_or("window has no rect")?;
                    ((l + r) / 2, (t + b) / 2)
                }
            };
            scroll(x, y, *dx, *dy)?;
            Ok(format!("Scrolled ({dx},{dy})."))
        }
        Do::WaitFor(cond) => {
            let w = wait_for(cond, Some(winutil::id_from_hwnd(hwnd)), step.timeout)?;
            let secs = w.elapsed.as_secs_f64();
            if w.met {
                Ok(format!("Found after {secs:.1}s: {}", w.what))
            } else {
                Err(format!("waited {secs:.1}s for {}", w.what))
            }
        }
        Do::Wait(s) => {
            interrupt::sleep(Duration::from_secs_f64(s.clamp(0.0, 60.0)))?;
            Ok(format!("Waited {s}s."))
        }
    }
}

/// Run steps in order, stop at the first one that fails, and report what the window
/// looks like once it has settled.
pub fn act(handle: Option<i64>, steps: &[Step], look: Option<&Look>) -> Result<Seen, String> {
    let by_index = steps
        .iter()
        .find_map(|s| s.aim.index)
        .and_then(uia::window_of)
        .filter(|&h| h != 0);
    let hwnd = target(handle.or(by_index))?;
    let before = open_windows();
    let mut text = String::new();
    let mut failed = false;
    for (i, step) in steps.iter().enumerate() {
        interrupt::check_job()?;
        let n = i + 1;
        let outcome = target(Some(winutil::id_from_hwnd(hwnd))).and_then(|h| run_step(h, step));
        // A stop by the user ends the call at once, without another look.
        interrupt::check_job()?;
        match outcome {
            Ok(msg) => text.push_str(&format!("{n}. {msg}\n")),
            Err(e) => {
                text.push_str(&format!("{n}. FAILED: {e}\n"));
                if n < steps.len() {
                    text.push_str(&format!("Steps {}-{} were not run.\n", n + 1, steps.len()));
                }
                failed = true;
                break;
            }
        }
    }
    let Some(look) = look else {
        return Ok(Seen { text, image: None });
    };
    // A failed step changed nothing itself, so a short look is enough.
    let limit = Duration::from_millis(if failed { 300 } else { 2000 });
    let snap = if winutil::is_window(hwnd) {
        settle(hwnd, look, limit)
    } else {
        interrupt::sleep(Duration::from_millis(150))?;
        Err("the window is closed".into())
    };
    interrupt::check_job()?;
    for h in open_windows().into_iter().filter(|h| !before.contains(h)) {
        text.push_str(&format!("new window: {}\n", window_line(h)));
        // Most likely what the agent looks at next.
        mirror::watch(h);
    }
    match snap {
        Ok((s, settled)) => {
            if !settled && !failed {
                text.push_str("note: the window is still changing\n");
            }
            render(hwnd, look, Some(s), text)
        }
        Err(e) => {
            text.push_str(&format!("note: {e}\n"));
            Ok(Seen { text, image: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(origin: (i32, i32), size: (i32, i32), v: u8) -> Bitmap {
        Bitmap {
            rgba: vec![v; (size.0 * size.1 * 4) as usize],
            width: size.0,
            height: size.1,
            origin_x: origin.0,
            origin_y: origin.1,
        }
    }

    #[test]
    fn popups_are_painted_in_place_and_may_reach_outside() {
        let out = compose(solid((10, 10), (4, 4), 50), &[solid((12, 12), (4, 1), 200)]);
        assert_eq!(
            (out.origin_x, out.origin_y, out.width, out.height),
            (10, 10, 6, 4)
        );
        let px = |x: usize, y: usize| out.rgba[(y * 6 + x) * 4];
        assert_eq!((px(0, 0), px(2, 2), px(5, 2), px(5, 0)), (50, 200, 200, 0));
    }

    #[test]
    fn pixel_hash_sees_a_single_changed_pixel() {
        let a = solid((0, 0), (64, 64), 7);
        let mut b = solid((0, 0), (64, 64), 7);
        assert_eq!(pixel_hash(&a), pixel_hash(&b));
        b.rgba[4 * 1000] = 8;
        assert_ne!(pixel_hash(&a), pixel_hash(&b));
    }

    #[test]
    fn conditions_read_like_a_sentence() {
        let c = Condition {
            text: Some("done".into()),
            gone: true,
            ..Default::default()
        };
        assert_eq!(c.describe(), "\"done\" to go away");
        assert!(Condition::default().is_empty());
    }
}
