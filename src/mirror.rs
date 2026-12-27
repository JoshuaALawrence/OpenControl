//! Copies of the control lists of windows in use, kept current in the background.
//!
//! Reading a window costs a round trip into the app per control. A copy answers instead,
//! but only when nothing can have changed since it was read: the window sent no new
//! picture, its process raised no accessibility event, and OpenControl did not act on
//! anything. When the changed pixels all lie inside single controls, only those controls
//! are read again. In every other case the caller reads the window itself.
//!
//! Without window capture there is no way to notice changes, so there are no copies.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, IAgileObject};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Interface;

use crate::capture::{Bitmap, wgc};
use crate::tree::{self, Fetch, Node, Rect};
use crate::{blocklist, interrupt, uia, winutil};

/// A window is watched for this long after its last use.
const KEEP: Duration = Duration::from_secs(60);
/// Changes that show neither in pixels nor in events are picked up after this time.
const MAX_AGE: Duration = Duration::from_secs(5);
/// How long an app gets to react to an action before its pixels are trusted again.
const REACTION: Duration = Duration::from_millis(150);
/// More changed controls than this are read together with the rest of the window.
const MAX_PATCHES: usize = 8;
const MAX_WATCHED: usize = 4;

/// The controls of one window. Any thread may use their UI Automation elements:
/// `Start::copy` refuses those that belong to one thread.
pub struct Controls(Vec<Node>);

unsafe impl Send for Controls {}
unsafe impl Sync for Controls {}

impl std::ops::Deref for Controls {
    type Target = Vec<Node>;
    fn deref(&self) -> &Vec<Node> {
        &self.0
    }
}

type Nodes = Arc<Controls>;
/// An open menu or dropdown and the number of its newest picture, if it is captured.
type Popup = (isize, Option<u64>);

struct Copy {
    nodes: Nodes,
    popups: Vec<Popup>,
    /// Everything up to this moment is in the copy.
    since: Instant,
    seq: u64,
    picture: Arc<Bitmap>,
    /// Some controls were read again on their own.
    patched: bool,
}

struct Watch {
    pid: u32,
    used: Instant,
    copy: Option<Copy>,
    /// The last event that can mean anything.
    event: Option<Instant>,
    /// Events that only concern the control with this window handle.
    hints: HashMap<isize, Instant>,
    next_read: Instant,
}

static WATCHED: LazyLock<Mutex<HashMap<isize, Watch>>> = LazyLock::new(Default::default);
static WAKE: Condvar = Condvar::new();
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
/// Set while a caller wants to read, so that the background read gets out of the way.
static CALLER_READS: AtomicBool = AtomicBool::new(false);
/// Milliseconds since `EPOCH` of the last action by OpenControl, 0 for none.
static TOUCHED: AtomicU64 = AtomicU64::new(0);
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

const WATCH_PID: u32 = WM_APP + 1;
const FORGET_PID: u32 = WM_APP + 2;

thread_local! {
    static IS_READER: Cell<bool> = const { Cell::new(false) };
    static HOOKS: RefCell<HashMap<u32, HWINEVENTHOOK>> = RefCell::new(HashMap::new());
}

fn watched() -> MutexGuard<'static, HashMap<isize, Watch>> {
    WATCHED.lock().unwrap_or_else(|e| e.into_inner())
}

fn handle(key: isize) -> HWND {
    HWND(key as *mut core::ffi::c_void)
}

/// OpenControl just did something that can change a window.
pub fn touch() {
    TOUCHED.store(EPOCH.elapsed().as_millis() as u64 + 1, Ordering::SeqCst);
}

/// The app had its chance to react to the last action.
pub fn settled() {
    TOUCHED.store(0, Ordering::SeqCst);
}

fn just_touched() -> bool {
    let t = TOUCHED.load(Ordering::SeqCst);
    t != 0 && EPOCH.elapsed().as_millis() as u64 + 1 < t + REACTION.as_millis() as u64
}

/// True on the background thread when it should stop reading.
pub fn give_way() -> bool {
    IS_READER.get() && CALLER_READS.load(Ordering::Relaxed)
}

/// Mark a window as in use, so that the next look at it finds a copy.
pub fn watch(hwnd: HWND) {
    if IS_READER.get()
        || blocklist::blocks(hwnd)
        || !winutil::is_window(hwnd)
        || unsafe { IsIconic(hwnd) }.as_bool()
    {
        return;
    }
    start_threads();
    let now = Instant::now();
    let mut all = watched();
    if let Some(w) = all.get_mut(&(hwnd.0 as isize)) {
        w.used = now;
    } else {
        if all.len() >= MAX_WATCHED
            && let Some(oldest) = all.iter().min_by_key(|(_, w)| w.used).map(|(k, _)| *k)
        {
            forget(&mut all, oldest);
        }
        let pid = winutil::window_pid(hwnd);
        all.insert(
            hwnd.0 as isize,
            Watch {
                pid,
                used: now,
                copy: None,
                event: None,
                hints: HashMap::new(),
                next_read: now,
            },
        );
        tell_hooks(WATCH_PID, pid);
    }
    drop(all);
    WAKE.notify_all();
}

/// Get windows ready that opened since the previous list. Those that were open before the
/// agent came are left alone until it asks for one.
pub fn listed(open: &[HWND]) {
    static KNOWN: Mutex<Option<HashSet<isize>>> = Mutex::new(None);
    let now: HashSet<isize> = open.iter().map(|h| h.0 as isize).collect();
    let before = KNOWN.lock().unwrap_or_else(|e| e.into_inner()).replace(now);
    let Some(before) = before else { return };
    let new = open.iter().filter(|h| !before.contains(&(h.0 as isize)));
    new.take(2).for_each(|&h| watch(h));
}

fn forget(all: &mut HashMap<isize, Watch>, key: isize) {
    if let Some(gone) = all.remove(&key)
        && !all.values().any(|w| w.pid == gone.pid)
    {
        tell_hooks(FORGET_PID, gone.pid);
    }
}

fn popups(hwnd: HWND) -> Vec<Popup> {
    let mut p: Vec<Popup> = winutil::transient_popups(hwnd)
        .into_iter()
        .filter(|&p| winutil::window_pid(p) == winutil::window_pid(hwnd) && !blocklist::blocks(p))
        .map(|p| (p.0 as isize, wgc::latest(p).map(|l| l.0)))
        .collect();
    p.sort_unstable();
    p
}

/// The current controls of a window if they are known without asking for all of them.
/// The caller has checked that the window is open and allowed.
pub fn current(hwnd: HWND) -> Option<Nodes> {
    if IS_READER.get() || just_touched() {
        return None;
    }
    let key = hwnd.0 as isize;
    let layers = popups(hwnd);
    let (nodes, seq, before, since, hints) = {
        let mut all = watched();
        let w = all.get_mut(&key)?;
        w.used = Instant::now();
        let c = w.copy.as_ref()?;
        // A popup that is not captured could have changed unseen.
        if c.popups != layers
            || layers.iter().any(|p| p.1.is_none())
            || c.since.elapsed() > MAX_AGE + Duration::from_secs(1)
            || w.event.is_some_and(|t| t >= c.since)
        {
            return None;
        }
        let hints: Vec<isize> = w
            .hints
            .iter()
            .filter(|(_, t)| **t >= c.since)
            .map(|(h, _)| *h)
            .collect();
        (c.nodes.clone(), c.seq, c.picture.clone(), c.since, hints)
    };
    let started = Instant::now();
    if hints.is_empty() && wgc::latest(hwnd)?.0 == seq {
        return Some(nodes);
    }
    let (seq, now) = wgc::picture(hwnd).ok()?;
    let stale = stale_controls(&nodes, &before, &now, &hints)?;
    let nodes = if stale.is_empty() {
        nodes
    } else {
        let mut fresh = nodes.0.clone();
        for i in stale {
            fresh[i] = read_again(&nodes[i])?;
        }
        Arc::new(Controls(fresh))
    };
    let mut all = watched();
    let w = all.get_mut(&key)?;
    // Something else happened meanwhile.
    if w.event.is_some_and(|t| t >= since) {
        return None;
    }
    if let Some(c) = w.copy.as_mut().filter(|c| c.since == since) {
        (c.nodes, c.seq, c.picture) = (nodes.clone(), seq, now);
        c.since = started;
        c.patched = true;
    }
    drop(all);
    WAKE.notify_all();
    Some(nodes)
}

/// Read one control again. `None` when it is no longer the same control in the same place.
fn read_again(old: &Node) -> Option<Node> {
    let auto = uia::automation().ok()?;
    let one = tree::request(&auto, Fetch::Element).ok()?;
    let e = unsafe { old.elem.as_ref()?.BuildUpdatedCache(&one) }.ok()?;
    if !uia::not_null(&e) {
        return None;
    }
    let mut n = tree::read_node(&e, old.depth);
    let same = n.rid == old.rid
        && n.ct == old.ct
        && n.rect == old.rect
        && n.offscreen == old.offscreen
        && n.is_leaf();
    n.visible = old.visible;
    same.then_some(n)
}

/// The controls that hold every changed pixel, or `None` when a change reaches beyond
/// single controls.
fn stale_controls(
    nodes: &[Node],
    before: &Bitmap,
    now: &Bitmap,
    hints: &[isize],
) -> Option<Vec<usize>> {
    let place = |b: &Bitmap| (b.origin_x, b.origin_y, b.width, b.height);
    if place(before) != place(now) {
        return None;
    }
    let mut stale = Vec::new();
    for h in hints {
        // A control without its own window says nothing about which part changed.
        let i = nodes
            .iter()
            .position(|n| n.hwnd != 0 && winutil::hwnd_from_id(n.hwnd).0 as isize == *h)?;
        stale.push(i);
    }
    for area in changed_areas(before, now, MAX_PATCHES * 64)? {
        let i = nodes.iter().rposition(|n| {
            n.visible
                .is_some_and(|v| v.0 < area.2 && area.0 < v.2 && v.1 < area.3 && area.1 < v.3)
        })?;
        let v = nodes[i].visible?;
        if v.0 > area.0 || v.1 > area.1 || v.2 < area.2 || v.3 < area.3 {
            return None;
        }
        stale.push(i);
    }
    stale.sort_unstable();
    stale.dedup();
    if !stale.is_empty()
        && let Some(f) = nodes.iter().position(|n| n.focused)
        && nodes[f].is_leaf()
        && !stale.contains(&f)
    {
        // The focus usually moves along with a change.
        stale.push(f);
    }
    (stale.len() <= MAX_PATCHES && stale.iter().all(|&i| nodes[i].is_leaf())).then_some(stale)
}

/// Screen rectangles that together hold every differing pixel, one per small tile.
/// `None` when more than `limit` tiles differ.
fn changed_areas(a: &Bitmap, b: &Bitmap, limit: usize) -> Option<Vec<Rect>> {
    const TILE: usize = 8;
    let (w, h) = (a.width as usize, a.height as usize);
    if a.rgba.len() != b.rgba.len() || a.rgba.len() != w * h * 4 {
        return None;
    }
    let mut out = Vec::new();
    for band in 0..h.div_ceil(TILE) {
        let rows = band * TILE..((band + 1) * TILE).min(h);
        let bytes = rows.start * w * 4..rows.end * w * 4;
        if a.rgba[bytes.clone()] == b.rgba[bytes] {
            continue;
        }
        for col in 0..w.div_ceil(TILE) {
            let cols = col * TILE..((col + 1) * TILE).min(w);
            let mut tight: Option<(usize, usize, usize, usize)> = None;
            for y in rows.clone() {
                let line = (y * w + cols.start) * 4..(y * w + cols.end) * 4;
                if a.rgba[line.clone()] == b.rgba[line] {
                    continue;
                }
                for x in cols.clone() {
                    let p = (y * w + x) * 4;
                    if a.rgba[p..p + 4] != b.rgba[p..p + 4] {
                        let t = tight.get_or_insert((x, y, x + 1, y + 1));
                        *t = (t.0.min(x), t.1.min(y), t.2.max(x + 1), t.3.max(y + 1));
                    }
                }
            }
            if let Some(t) = tight {
                if out.len() >= limit {
                    return None;
                }
                let (ox, oy) = (a.origin_x, a.origin_y);
                out.push((
                    ox + t.0 as i32,
                    oy + t.1 as i32,
                    ox + t.2 as i32,
                    oy + t.3 as i32,
                ));
            }
        }
    }
    Some(out)
}

/// Held while a caller reads a window itself.
pub struct CallerReads;

impl CallerReads {
    pub fn begin() -> Option<CallerReads> {
        if IS_READER.get() {
            return None;
        }
        CALLER_READS.store(true, Ordering::SeqCst);
        Some(CallerReads)
    }
}

impl Drop for CallerReads {
    fn drop(&mut self) {
        CALLER_READS.store(false, Ordering::SeqCst);
        WAKE.notify_all();
    }
}

/// When the window last changed visibly or raised an event, if it is being watched.
pub fn last_change(hwnd: HWND) -> Option<Instant> {
    let picture = wgc::latest(hwnd)?.1;
    let layers = winutil::transient_popups(hwnd).into_iter();
    let layers: Vec<Instant> = layers.filter_map(wgc::latest).map(|l| l.1).collect();
    let all = watched();
    let w = all.get(&(hwnd.0 as isize))?;
    let events = w.hints.values().copied().chain(w.event).chain(layers);
    Some(events.fold(picture, Instant::max))
}

// ---- background threads ----------------------------------------------------

fn start_threads() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for (name, body) in [
            ("oc-window-events", hook_loop as fn()),
            ("oc-window-reader", read_loop as fn()),
        ] {
            if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(body) {
                eprintln!("opencontrol: {name} could not start ({e}); windows are read on demand");
            }
        }
    });
}

fn read_loop() {
    crate::worker::init_dpi();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    IS_READER.set(true);
    let mut captures_open = false;
    loop {
        let mut all = watched();
        let gone: Vec<isize> = all
            .iter()
            .filter(|(k, w)| w.used.elapsed() > KEEP || !winutil::is_window(handle(**k)))
            .map(|(k, _)| *k)
            .collect();
        for k in gone {
            forget(&mut all, k);
        }
        let now = Instant::now();
        let busy = CALLER_READS.load(Ordering::SeqCst) || just_touched();
        let due = (!busy && !interrupt::is_interrupted())
            .then(|| {
                all.iter()
                    .filter(|(k, w)| now >= w.next_read && is_due(handle(**k), w))
                    .max_by_key(|(_, w)| w.used)
                    .map(|(k, _)| *k)
            })
            .flatten();
        let Some(key) = due else {
            let nap = if all.is_empty() {
                Duration::from_secs(if captures_open { 5 } else { 3600 })
            } else {
                Duration::from_millis(25)
            };
            drop(WAKE.wait_timeout(all, nap));
            captures_open = wgc::close_idle();
            continue;
        };
        drop(all);
        captures_open = true;
        let started = Instant::now();
        let copy = take_copy(handle(key));
        // Reading costs the app time too, so it gets at least four times as long to rest.
        let rest =
            (started.elapsed() * 4).max(Duration::from_millis(if copy.is_ok() { 0 } else { 500 }));
        if let Some(w) = watched().get_mut(&key) {
            w.next_read = Instant::now() + rest;
            match copy {
                Ok(Some(c)) => {
                    w.hints.retain(|_, t| *t >= c.since);
                    w.copy = Some(c);
                }
                // Interrupted by a caller: that read is over soon.
                Ok(None) => w.next_read = Instant::now() + Duration::from_millis(20),
                Err(_) => w.copy = None,
            }
        }
    }
}

fn is_due(hwnd: HWND, w: &Watch) -> bool {
    let Some(c) = &w.copy else { return true };
    let latest = wgc::latest(hwnd);
    let event = w.hints.values().copied().chain(w.event).max();
    let changed = latest.is_none_or(|(seq, _)| seq != c.seq)
        || event.is_some_and(|t| t >= c.since)
        || c.patched
        || popups(hwnd) != c.popups;
    if !changed {
        return c.since.elapsed() >= MAX_AGE;
    }
    // Let a burst of changes pass, but not for ever.
    let last = event.into_iter().chain(latest.map(|l| l.1)).max();
    last.is_none_or(|t| t.elapsed() >= Duration::from_millis(40))
        || c.since.elapsed() >= Duration::from_secs(1)
}

/// What a window looked like just before all of it is read.
pub struct Start {
    since: Instant,
    seq: u64,
    picture: Arc<Bitmap>,
    popups: Vec<Popup>,
}

impl Start {
    fn take(hwnd: HWND) -> Result<Start, String> {
        let since = Instant::now();
        let (seq, picture) = wgc::picture(hwnd)?;
        Ok(Start {
            since,
            seq,
            picture,
            popups: popups(hwnd),
        })
    }

    /// Only when the window is being captured already; opening that takes too long here.
    pub fn quick(hwnd: HWND) -> Option<Start> {
        if IS_READER.get() || just_touched() || wgc::latest(hwnd).is_none() {
            return None;
        }
        Start::take(hwnd).ok()
    }

    /// Keep what a caller read for the next call.
    pub fn keep(self, hwnd: HWND, nodes: &[Node]) {
        if let Ok(c) = self.copy(nodes.to_vec())
            && let Some(w) = watched().get_mut(&(hwnd.0 as isize))
        {
            w.hints.retain(|_, t| *t >= c.since);
            w.copy = Some(c);
        }
    }

    fn copy(self, nodes: Vec<Node>) -> Result<Copy, String> {
        let agile = |n: &Node| {
            n.elem
                .as_ref()
                .is_none_or(|e| e.cast::<IAgileObject>().is_ok())
        };
        if !nodes.iter().all(agile) {
            return Err("controls cannot be shared between threads".into());
        }
        Ok(Copy {
            nodes: Arc::new(Controls(nodes)),
            popups: self.popups,
            since: self.since,
            seq: self.seq,
            picture: self.picture,
            patched: false,
        })
    }
}

/// Read a whole window. `Ok(None)` when a caller needed the app meanwhile.
fn take_copy(hwnd: HWND) -> Result<Option<Copy>, String> {
    blocklist::allow(hwnd)?;
    // Popups are captured too from here on.
    for (p, _) in popups(hwnd).iter().filter(|p| p.1.is_none()) {
        let _ = wgc::picture(handle(*p));
    }
    let start = Start::take(hwnd)?;
    let (nodes, cut) = tree::read(Some(hwnd), &uia::FIND)?;
    if cut.is_some() {
        return if give_way() {
            Ok(None)
        } else {
            Err("incomplete".into())
        };
    }
    start.copy(nodes).map(Some)
}

fn tell_hooks(what: u32, pid: u32) {
    let thread = HOOK_THREAD.load(Ordering::SeqCst);
    if thread != 0 {
        unsafe {
            let _ = PostThreadMessageW(thread, what, WPARAM(pid as usize), LPARAM(0));
        }
    }
}

fn hook_loop() {
    crate::worker::init_dpi();
    let mut msg = MSG::default();
    unsafe {
        // Creates the message queue before anyone posts to it.
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        HOOK_THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
    }
    // Windows that were added before this thread was ready.
    let pids: Vec<u32> = watched().values().map(|w| w.pid).collect();
    pids.into_iter().for_each(hook);
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        match (msg.hwnd.0.is_null(), msg.message) {
            (true, WATCH_PID) => hook(msg.wParam.0 as u32),
            (true, FORGET_PID) => {
                if let Some(h) = HOOKS.with(|m| m.borrow_mut().remove(&(msg.wParam.0 as u32))) {
                    unsafe {
                        let _ = UnhookWinEvent(h);
                    }
                }
            }
            _ => unsafe {
                DispatchMessageW(&msg);
            },
        }
    }
}

fn hook(pid: u32) {
    HOOKS.with(|m| {
        let mut m = m.borrow_mut();
        if pid == 0 || m.contains_key(&pid) {
            return;
        }
        let h = unsafe {
            SetWinEventHook(
                EVENT_MIN,
                EVENT_MAX,
                None,
                Some(on_event),
                pid,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if !h.is_invalid() {
            m.insert(pid, h);
        }
    });
}

unsafe extern "system" fn on_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if object == OBJID_CARET.0 || object == OBJID_CURSOR.0 {
        return;
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let now = Instant::now();
    let mut all = watched();
    let single = hwnd != root
        && matches!(
            event,
            EVENT_OBJECT_NAMECHANGE
                | EVENT_OBJECT_VALUECHANGE
                | EVENT_OBJECT_STATECHANGE
                | EVENT_OBJECT_FOCUS
                | EVENT_OBJECT_INVOKED
                | EVENT_OBJECT_TEXTSELECTIONCHANGED
        );
    let pid = winutil::window_pid(hwnd);
    for (key, w) in all.iter_mut() {
        let own = root.0 as isize == *key;
        // A window that is already gone, or another one of the same app.
        if !(own || pid == 0 || w.pid == pid) {
            continue;
        }
        if own && single {
            w.hints.insert(hwnd.0 as isize, now);
        } else {
            w.event = Some(now);
        }
    }
    drop(all);
    WAKE.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(w: i32, h: i32) -> Bitmap {
        Bitmap {
            rgba: vec![0; (w * h * 4) as usize],
            width: w,
            height: h,
            origin_x: 100,
            origin_y: 50,
        }
    }

    fn control(ct: i32, name: &str, r: Rect) -> Node {
        Node {
            ct,
            name: name.into(),
            rect: Some(r),
            visible: Some(r),
            enabled: true,
            ..Default::default()
        }
    }

    fn window() -> Vec<Node> {
        vec![
            control(50032, "Window", (100, 50, 300, 250)),
            control(50020, "Status", (110, 60, 180, 80)),
            control(50000, "Save", (110, 90, 180, 120)),
        ]
    }

    fn paint(b: &mut Bitmap, x: i32, y: i32) {
        let p = ((y - b.origin_y) * b.width + x - b.origin_x) as usize * 4;
        b.rgba[p] = 255;
    }

    #[test]
    fn equal_pictures_leave_nothing_stale() {
        let a = bitmap(200, 200);
        assert_eq!(stale_controls(&window(), &a, &a, &[]), Some(vec![]));
    }

    #[test]
    fn a_change_inside_one_control_names_that_control() {
        let (a, mut b) = (bitmap(200, 200), bitmap(200, 200));
        paint(&mut b, 111, 61);
        paint(&mut b, 179, 79);
        assert_eq!(stale_controls(&window(), &a, &b, &[]), Some(vec![1]));
        paint(&mut b, 150, 100);
        assert_eq!(stale_controls(&window(), &a, &b, &[]), Some(vec![1, 2]));
    }

    #[test]
    fn a_change_between_controls_needs_a_full_read() {
        let (a, mut b) = (bitmap(200, 200), bitmap(200, 200));
        paint(&mut b, 250, 200);
        assert_eq!(stale_controls(&window(), &a, &b, &[]), None);
    }

    #[test]
    fn a_moved_window_needs_a_full_read() {
        let (a, mut b) = (bitmap(200, 200), bitmap(200, 200));
        b.origin_x += 5;
        assert_eq!(stale_controls(&window(), &a, &b, &[]), None);
    }

    #[test]
    fn an_event_of_an_unknown_control_needs_a_full_read() {
        let a = bitmap(200, 200);
        assert_eq!(stale_controls(&window(), &a, &a, &[77]), None);
    }
}
