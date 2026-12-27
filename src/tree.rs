//! Snapshots of the controls a window currently shows.
//!
//! Reading a whole accessibility tree costs roughly one provider round trip per
//! element inside the target app, so long lists make a full read slow and mostly
//! useless. Native windows are therefore walked lazily: subtrees that are scrolled
//! or clipped out of view are never requested. Browser content reports its
//! off-screen state reliably and answers bulk queries quickly, so it is fetched in
//! one filtered call instead.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::core::BSTR;

use crate::uia::{UIA_TIMEOUT, automation, control_type_name, not_null, register};
use crate::{mirror, winutil};

pub type Rect = (i32, i32, i32, i32);

pub const P_INVOKE: u16 = 1;
pub const P_VALUE: u16 = 2;
pub const P_RANGE: u16 = 4;
pub const P_TOGGLE: u16 = 8;
pub const P_EXPAND: u16 = 16;
pub const P_SELECT: u16 = 32;
pub const P_SCROLL: u16 = 64;
pub const P_SCROLLITEM: u16 = 128;

const PATTERNS: [(UIA_PROPERTY_ID, u16, &str); 8] = [
    (UIA_IsInvokePatternAvailablePropertyId, P_INVOKE, "invoke"),
    (UIA_IsValuePatternAvailablePropertyId, P_VALUE, "value"),
    (UIA_IsRangeValuePatternAvailablePropertyId, P_RANGE, "range"),
    (UIA_IsTogglePatternAvailablePropertyId, P_TOGGLE, "toggle"),
    (
        UIA_IsExpandCollapsePatternAvailablePropertyId,
        P_EXPAND,
        "expandcollapse",
    ),
    (
        UIA_IsSelectionItemPatternAvailablePropertyId,
        P_SELECT,
        "select",
    ),
    (UIA_IsScrollPatternAvailablePropertyId, P_SCROLL, "scroll"),
    (
        UIA_IsScrollItemPatternAvailablePropertyId,
        P_SCROLLITEM,
        "scrollitem",
    ),
];

const PROPERTIES: [UIA_PROPERTY_ID; 21] = [
    UIA_NamePropertyId,
    UIA_ControlTypePropertyId,
    UIA_BoundingRectanglePropertyId,
    UIA_AutomationIdPropertyId,
    UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId,
    UIA_IsPasswordPropertyId,
    UIA_HasKeyboardFocusPropertyId,
    UIA_RuntimeIdPropertyId,
    UIA_FrameworkIdPropertyId,
    UIA_NativeWindowHandlePropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
    UIA_ValueValuePropertyId,
    UIA_ValueIsReadOnlyPropertyId,
    UIA_RangeValueValuePropertyId,
    UIA_ScrollVerticalScrollPercentPropertyId,
    UIA_ScrollVerticallyScrollablePropertyId,
    UIA_ScrollHorizontallyScrollablePropertyId,
    UIA_ClassNamePropertyId,
];

const BUTTON: i32 = 50000;
const CHECKBOX: i32 = 50002;
const COMBOBOX: i32 = 50003;
const EDIT: i32 = 50004;
const HYPERLINK: i32 = 50005;
const IMAGE: i32 = 50006;
const LISTITEM: i32 = 50007;
const LIST: i32 = 50008;
const MENU: i32 = 50009;
const MENUITEM: i32 = 50011;
const PROGRESSBAR: i32 = 50012;
const RADIOBUTTON: i32 = 50013;
const SCROLLBAR: i32 = 50014;
const SLIDER: i32 = 50015;
const TABITEM: i32 = 50019;
const TEXT: i32 = 50020;
const TOOLTIP: i32 = 50022;
const TREE: i32 = 50023;
const TREEITEM: i32 = 50024;
const CUSTOM: i32 = 50025;
const GROUP: i32 = 50026;
const THUMB: i32 = 50027;
const DATAGRID: i32 = 50028;
const DOCUMENT: i32 = 50030;
const SPLITBUTTON: i32 = 50031;
const WINDOW: i32 = 50032;
const PANE: i32 = 50033;
const TABLE: i32 = 50036;
const TITLEBAR: i32 = 50037;
const SEPARATOR: i32 = 50038;

const VALUE_CHARS: usize = 80;
/// Elements requested from the app per snapshot, whatever is finally shown.
const MAX_FETCHED: usize = 6000;
const TIME_BUDGET: Duration = Duration::from_secs(10);

/// One element with everything the snapshot needs, read from a single fetch.
#[derive(Clone, Default)]
pub struct Node {
    pub depth: usize,
    pub ct: i32,
    pub name: String,
    pub aid: String,
    /// Full bounds in screen pixels.
    pub rect: Option<Rect>,
    /// The part of `rect` its scrolling ancestors leave visible.
    pub visible: Option<Rect>,
    pub enabled: bool,
    pub offscreen: bool,
    pub password: bool,
    pub focused: bool,
    pub read_only: bool,
    pub patterns: u16,
    pub value: String,
    pub toggle: Option<i32>,
    pub expand: Option<i32>,
    pub selected: bool,
    /// Vertical scroll position in percent, when the element can scroll vertically.
    pub scroll: Option<i32>,
    pub scrolls_sideways: bool,
    pub web: bool,
    pub hwnd: i64,
    pub rid: Vec<i32>,
    pub elem: Option<IUIAutomationElement>,
}

impl Node {
    /// True when children outside this element's bounds cannot be seen.
    fn clips(&self) -> bool {
        self.patterns & P_SCROLL != 0
            || matches!(self.ct, LIST | TREE | DATAGRID | TABLE | WINDOW | DOCUMENT)
    }

    fn is_layer(&self) -> bool {
        matches!(self.ct, WINDOW | MENU | TOOLTIP)
    }

    /// Types whose children repeat the element itself.
    pub fn is_leaf(&self) -> bool {
        matches!(
            self.ct,
            TEXT | EDIT | IMAGE | SEPARATOR | SCROLLBAR | THUMB | SLIDER | PROGRESSBAR
        ) || (!self.name.is_empty()
            && matches!(self.ct, BUTTON | CHECKBOX | RADIOBUTTON | HYPERLINK))
            || (self.ct == COMBOBOX && self.patterns & P_VALUE != 0 && self.expand != Some(1))
    }
}

fn prop(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> VARIANT {
    unsafe { e.GetCachedPropertyValue(id) }.unwrap_or_default()
}
fn prop_bool(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> bool {
    bool::try_from(&prop(e, id)).unwrap_or(false)
}
fn prop_i32(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<i32> {
    i32::try_from(&prop(e, id)).ok()
}
fn prop_f64(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<f64> {
    f64::try_from(&prop(e, id)).ok()
}
fn prop_str(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> String {
    BSTR::try_from(&prop(e, id))
        .map(|b| b.display().to_string())
        .unwrap_or_default()
}

/// The runtime id identifies an element for as long as it exists.
fn runtime_id(e: &IUIAutomationElement) -> Vec<i32> {
    const VT_ARRAY_I4: u16 = 0x2000 | 3;
    let v = prop(e, UIA_RuntimeIdPropertyId);
    let raw = &v as *const VARIANT as *const u8;
    // VARIANT layout: 16-bit type tag at offset 0, payload pointer at offset 8.
    unsafe {
        if *(raw as *const u16) != VT_ARRAY_I4 {
            return Vec::new();
        }
        let array = *(raw.add(8) as *const *const SAFEARRAY);
        if array.is_null() || (*array).cDims != 1 || (*array).pvData.is_null() {
            return Vec::new();
        }
        let n = (*array).rgsabound[0].cElements as usize;
        std::slice::from_raw_parts((*array).pvData as *const i32, n.min(64)).to_vec()
    }
}

/// Read a node out of an element whose properties were cached by `request`.
pub fn read_node(e: &IUIAutomationElement, depth: usize) -> Node {
    let mut patterns = 0;
    for (id, bit, _) in PATTERNS {
        if prop_bool(e, id) {
            patterns |= bit;
        }
    }
    let has = |bit: u16| patterns & bit != 0;
    let password = prop_bool(e, UIA_IsPasswordPropertyId);
    let ct = unsafe { e.CachedControlType() }.map(|c| c.0).unwrap_or(0);
    let value = if password {
        String::new()
    } else if has(P_VALUE) {
        prop_str(e, UIA_ValueValuePropertyId)
    } else if has(P_RANGE) && ct != SCROLLBAR {
        prop_f64(e, UIA_RangeValueValuePropertyId)
            .map(|v| format!("{}", (v * 100.0).round() / 100.0))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let rect = unsafe { e.CachedBoundingRectangle() }
        .ok()
        .filter(|r| r.right > r.left && r.bottom > r.top)
        .map(|r| (r.left, r.top, r.right, r.bottom));
    let framework = prop_str(e, UIA_FrameworkIdPropertyId);
    Node {
        depth,
        ct,
        name: clean(
            &unsafe { e.CachedName() }
                .map(|b| b.display().to_string())
                .unwrap_or_default(),
        ),
        aid: unsafe { e.CachedAutomationId() }
            .map(|b| b.display().to_string())
            .unwrap_or_default(),
        rect,
        visible: rect,
        enabled: unsafe { e.CachedIsEnabled() }
            .map(|b| b.as_bool())
            .unwrap_or(true),
        offscreen: unsafe { e.CachedIsOffscreen() }
            .map(|b| b.as_bool())
            .unwrap_or(false),
        password,
        focused: prop_bool(e, UIA_HasKeyboardFocusPropertyId),
        read_only: has(P_VALUE) && prop_bool(e, UIA_ValueIsReadOnlyPropertyId),
        patterns,
        value,
        toggle: has(P_TOGGLE)
            .then(|| prop_i32(e, UIA_ToggleToggleStatePropertyId))
            .flatten(),
        expand: has(P_EXPAND)
            .then(|| prop_i32(e, UIA_ExpandCollapseExpandCollapseStatePropertyId))
            .flatten(),
        selected: has(P_SELECT) && prop_bool(e, UIA_SelectionItemIsSelectedPropertyId),
        scroll: (has(P_SCROLL) && prop_bool(e, UIA_ScrollVerticallyScrollablePropertyId))
            .then(|| prop_f64(e, UIA_ScrollVerticalScrollPercentPropertyId))
            .flatten()
            .map(|p| p.round() as i32),
        scrolls_sideways: has(P_SCROLL) && prop_bool(e, UIA_ScrollHorizontallyScrollablePropertyId),
        web: matches!(framework.as_str(), "Chrome" | "Gecko"),
        hwnd: prop_i32(e, UIA_NativeWindowHandlePropertyId).unwrap_or(0) as u32 as i64,
        rid: runtime_id(e),
        elem: Some(e.clone()),
    }
}

/// Collapse whitespace so one element always stays on one line.
fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.len() > 400 {
            break;
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
pub enum Fetch {
    Element,
    VisibleSubtree,
    WholeSubtree,
}

/// A cache request holding every property `read_node` uses.
pub fn request(auto: &IUIAutomation, fetch: Fetch) -> Result<IUIAutomationCacheRequest, String> {
    let run = || -> windows::core::Result<IUIAutomationCacheRequest> {
        unsafe {
            let cr = auto.CreateCacheRequest()?;
            cr.SetTreeScope(if fetch == Fetch::Element {
                TreeScope_Element
            } else {
                TreeScope_Subtree
            })?;
            cr.SetAutomationElementMode(AutomationElementMode_Full)?;
            for id in PROPERTIES
                .into_iter()
                .chain(PATTERNS.into_iter().map(|p| p.0))
            {
                cr.AddProperty(id)?;
            }
            if fetch == Fetch::VisibleSubtree {
                let on_screen =
                    auto.CreatePropertyCondition(UIA_IsOffscreenPropertyId, &VARIANT::from(false))?;
                let filter = auto.CreateAndCondition(&auto.ControlViewCondition()?, &on_screen)?;
                cr.SetTreeFilter(&filter)?;
            }
            Ok(cr)
        }
    };
    run().map_err(|e| format!("UI Automation cache request failed: {e}"))
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let r = (a.0.max(b.0), a.1.max(b.1), a.2.min(b.2), a.3.min(b.3));
    (r.2 > r.0 && r.3 > r.1).then_some(r)
}

struct Walk<'a> {
    auto: &'a IUIAutomation,
    walker: IUIAutomationTreeWalker,
    one: IUIAutomationCacheRequest,
    bulk: Option<IUIAutomationCacheRequest>,
    opts: &'a Options,
    nodes: Vec<Node>,
    fetched: usize,
    deadline: Instant,
    /// Why the walk ended early, if it did.
    cut: Option<&'static str>,
}

impl Walk<'_> {
    fn stop(&mut self) -> bool {
        if self.cut.is_none() {
            if self.fetched >= MAX_FETCHED {
                self.cut = Some("element limit reached");
            } else if Instant::now() >= self.deadline {
                self.cut = Some("the app answers slowly, partial result");
            } else if crate::mirror::give_way() {
                self.cut = Some("another read came first");
            } else if crate::interrupt::is_interrupted() {
                self.cut = Some("stopped by the user");
            }
        }
        self.cut.is_some()
    }

    fn step(
        &mut self,
        next: windows::core::Result<IUIAutomationElement>,
    ) -> Option<IUIAutomationElement> {
        match next {
            Ok(e) if not_null(&e) => {
                self.fetched += 1;
                Some(e)
            }
            Err(e) if e.code().0 == UIA_TIMEOUT => {
                self.cut = Some("the app stopped answering, partial result");
                None
            }
            _ => None,
        }
    }

    /// Add an already fetched native element and whatever is visible below it.
    fn native(&mut self, elem: &IUIAutomationElement, depth: usize, clip: Option<Rect>) -> Seen {
        let mut node = read_node(elem, depth);
        if node.web {
            return self.web(elem, depth);
        }
        let clip = if node.is_layer() { None } else { clip };
        node.visible = match (node.rect, clip) {
            (Some(r), Some(c)) => intersect(r, c),
            (r, _) => r,
        };
        let hidden = node.offscreen || (node.rect.is_some() && node.visible.is_none());
        let past = match (node.rect, clip) {
            (Some(r), Some(c)) => r.1 >= c.3 || r.0 >= c.2,
            (None, _) => node.offscreen,
            _ => false,
        };
        // A container without bounds can still own a visible popup layer; a clipped one
        // cannot show anything.
        let holder = node.rect.is_none()
            && depth <= 2
            && matches!(node.ct, WINDOW | PANE | GROUP | CUSTOM | MENU);
        if hidden && !holder {
            return if past { Seen::Past } else { Seen::Before };
        }
        let descend = depth < self.opts.max_depth && (self.opts.detailed || !node.is_leaf());
        let list_like = node.clips() || node.scroll.is_some();
        let inner = if node.clips() {
            node.visible.or(clip)
        } else {
            clip
        };
        self.nodes.push(node);
        if descend {
            self.children(elem, depth + 1, inner, list_like);
        }
        Seen::Visible
    }

    fn children(
        &mut self,
        parent: &IUIAutomationElement,
        depth: usize,
        clip: Option<Rect>,
        list_like: bool,
    ) {
        // Lists are ordered, so a run of items past the visible area ends them. Other
        // containers give no such guarantee and get a much longer look.
        let patience = if list_like { 12 } else { 80 };
        let mut past = 0;
        let mut any_visible = false;
        let first = unsafe {
            self.walker
                .GetFirstChildElementBuildCache(parent, &self.one)
        };
        let mut child = self.step(first);
        while let Some(e) = child {
            if self.stop() {
                return;
            }
            match self.native(&e, depth, clip) {
                Seen::Visible => {
                    any_visible = true;
                    past = 0;
                }
                Seen::Past => past += 1,
                Seen::Before => {}
            }
            if past >= patience && (any_visible || past >= 200) {
                return;
            }
            let next = unsafe { self.walker.GetNextSiblingElementBuildCache(&e, &self.one) };
            child = self.step(next);
        }
    }

    /// Fetch browser content below `elem` with one filtered bulk call.
    fn web(&mut self, elem: &IUIAutomationElement, depth: usize) -> Seen {
        let bulk = match &self.bulk {
            Some(b) => b.clone(),
            None => match request(self.auto, Fetch::VisibleSubtree) {
                Ok(b) => self.bulk.insert(b).clone(),
                Err(_) => return Seen::Before,
            },
        };
        let fetched = unsafe { elem.BuildUpdatedCache(&bulk) };
        let Some(root) = self.step(fetched) else {
            return Seen::Before;
        };
        self.cached(&root, depth);
        Seen::Visible
    }

    /// Add a bulk-fetched subtree; no further calls into the app.
    fn cached(&mut self, elem: &IUIAutomationElement, depth: usize) {
        if self.nodes.len() >= MAX_FETCHED {
            self.cut = Some("element limit reached");
            return;
        }
        self.nodes.push(read_node(elem, depth));
        if depth >= self.opts.max_depth {
            return;
        }
        let Ok(children) = (unsafe { elem.GetCachedChildren() }) else {
            return;
        };
        for i in 0..unsafe { children.Length() }.unwrap_or(0) {
            if let Ok(c) = unsafe { children.GetElement(i) } {
                self.fetched += 1;
                self.cached(&c, depth + 1);
            }
        }
    }
}

enum Seen {
    Visible,
    Before,
    Past,
}

#[derive(Clone)]
pub struct Options {
    pub max_elements: usize,
    pub max_depth: usize,
    /// Keep every container and add automation ids.
    pub detailed: bool,
    /// Also list controls that are scrolled or clipped out of view.
    pub include_offscreen: bool,
}

/// One line of a snapshot.
#[derive(Clone, PartialEq, Debug)]
pub struct Shown {
    pub index: usize,
    pub depth: usize,
    pub parent: Option<usize>,
    /// Everything about the control except its position.
    pub text: String,
    pub visible: Option<Rect>,
    pub actionable: bool,
}

pub struct Snapshot {
    pub hwnd: i64,
    pub shown: Vec<Shown>,
    pub note: Option<String>,
    pub focused: Option<String>,
    pub selected_text: Option<String>,
    pub document_text: Option<String>,
}

/// Browser windows that had time to build their page tree.
static WARMED: LazyLock<Mutex<HashSet<i64>>> = LazyLock::new(Default::default);

thread_local! {
    static LAST: RefCell<HashMap<i64, Vec<Shown>>> = RefCell::new(HashMap::new());
}

/// Read the controls of a window (or of the whole desktop) as raw nodes.
pub fn read(
    hwnd: Option<HWND>,
    opts: &Options,
) -> Result<(Vec<Node>, Option<&'static str>), String> {
    let auto = automation()?;
    if let Some(h) = hwnd {
        if !winutil::is_window(h) {
            return Err("window is not open".into());
        }
        crate::blocklist::allow(h)?;
        if winutil::is_hung(h) {
            return Err(
                "the window is not responding, so its controls cannot be read; wait or use a \
                 screenshot"
                    .into(),
            );
        }
    }
    let plain = !opts.detailed && !opts.include_offscreen;
    let Some(h) = hwnd.filter(|_| plain) else {
        return read_live(&auto, hwnd, opts);
    };
    if let Some(nodes) = mirror::current(h) {
        return Ok((nodes.to_vec(), None));
    }
    mirror::watch(h);
    let start = mirror::Start::quick(h);
    let (nodes, cut) = read_live(&auto, hwnd, opts)?;
    if let Some(s) = start.filter(|_| cut.is_none()) {
        s.keep(h, &nodes);
    }
    Ok((nodes, cut))
}

fn read_live(
    auto: &IUIAutomation,
    hwnd: Option<HWND>,
    opts: &Options,
) -> Result<(Vec<Node>, Option<&'static str>), String> {
    let _reading = mirror::CallerReads::begin();
    let one = request(auto, Fetch::Element)?;
    let mut walk = Walk {
        walker: unsafe { auto.ControlViewWalker() }.map_err(|e| format!("tree walker: {e}"))?,
        auto,
        one: one.clone(),
        bulk: None,
        opts,
        nodes: Vec::new(),
        fetched: 0,
        deadline: Instant::now() + TIME_BUDGET,
        cut: None,
    };
    let Some(h) = hwnd else {
        let root = unsafe { auto.GetRootElementBuildCache(&one) }
            .map_err(|e| format!("desktop element: {e}"))?;
        walk.native(&root, 0, None);
        return Ok((walk.nodes, walk.cut));
    };

    // Open menus and dropdowns are separate windows, and what the user would act on
    // next, so they come first.
    let pid = winutil::window_pid(h);
    let mut layers: Vec<HWND> = winutil::transient_popups(h)
        .into_iter()
        .filter(|&p| winutil::window_pid(p) == pid && !crate::blocklist::blocks(p))
        .collect();
    layers.reverse();
    for popup in layers {
        if let Ok(e) = unsafe { auto.ElementFromHandleBuildCache(popup, &one) } {
            walk.native(&e, 0, None);
        }
    }
    let popups = walk.nodes.len();

    let root = unsafe { auto.ElementFromHandleBuildCache(h, &one) }.map_err(|e| {
        if e.code().0 == UIA_TIMEOUT {
            "the app did not answer in time; wait or use a screenshot".to_string()
        } else {
            format!("window has no UI Automation element: {e}")
        }
    })?;
    if opts.include_offscreen {
        let whole = request(auto, Fetch::WholeSubtree)?;
        let tree = unsafe { root.BuildUpdatedCache(&whole) }
            .map_err(|e| format!("reading the whole tree failed: {e}"))?;
        walk.cached(&tree, 0);
    } else if is_browser(&winutil::window_class(h)) {
        walk.web(&root, 0);
        warm_up(&mut walk, h, &root, popups);
    } else {
        walk.native(&root, 0, None);
        // Some providers report everything as off-screen; better too much than nothing.
        if walk.nodes.len() <= popups + 1 && walk.cut.is_none() {
            let whole = request(auto, Fetch::WholeSubtree)?;
            if let Ok(tree) = unsafe { root.BuildUpdatedCache(&whole) } {
                walk.nodes.truncate(popups);
                walk.cached(&tree, 0);
            }
        }
    }
    let mut seen = HashSet::new();
    let cut = walk.cut;
    let nodes = walk.nodes;
    let nodes = if popups == 0 {
        nodes
    } else {
        // A popup can also be reachable below the window itself.
        nodes
            .into_iter()
            .filter(|n| n.rid.is_empty() || seen.insert(n.rid.clone()))
            .collect()
    };
    Ok((nodes, cut))
}

pub fn is_browser(class: &str) -> bool {
    class.starts_with("Chrome_WidgetWin") || class == "MozillaWindowClass"
}

/// Browsers build page accessibility only after the first request. Wait briefly, once
/// per window, for a page that has a document but no content yet.
fn warm_up(walk: &mut Walk, hwnd: HWND, root: &IUIAutomationElement, popups: usize) {
    let id = winutil::id_from_hwnd(hwnd);
    let warmed = || WARMED.lock().unwrap_or_else(|e| e.into_inner());
    if warmed().contains(&id) {
        return;
    }
    let started = Instant::now();
    let mut last = 0;
    while started.elapsed() < Duration::from_millis(2500)
        && walk.cut.is_none()
        && (!has_page_content(&walk.nodes) || walk.nodes.len() != last)
    {
        last = walk.nodes.len();
        std::thread::sleep(Duration::from_millis(120));
        walk.nodes.truncate(popups);
        walk.web(root, 0);
        walk.stop();
    }
    if walk.cut.is_none() {
        let mut w = warmed();
        if w.len() > 512 {
            w.clear();
        }
        w.insert(id);
    }
}

fn has_page_content(nodes: &[Node]) -> bool {
    nodes
        .windows(2)
        .any(|w| w[0].ct == DOCUMENT && w[1].depth > w[0].depth)
}

/// What the concise view keeps, as (node position, depth, parent position).
fn select(nodes: &[Node], opts: &Options) -> Vec<(usize, usize, Option<usize>)> {
    let mut out: Vec<(usize, usize, Option<usize>)> = Vec::new();
    // Chain of kept ancestors: (raw depth, position in nodes, shown depth).
    let mut chain: Vec<(usize, usize, usize)> = Vec::new();
    let mut skip_below: Option<usize> = None;
    for (i, n) in nodes.iter().enumerate() {
        if skip_below.is_some_and(|d| n.depth > d) {
            continue;
        }
        skip_below = None;
        while chain.last().is_some_and(|c| c.0 >= n.depth) {
            chain.pop();
        }
        let parent = chain.last().map(|c| c.1);
        if !opts.detailed {
            if n.ct == SCROLLBAR {
                skip_below = Some(n.depth);
                continue;
            }
            if !worth_showing(n, parent.map(|p| &nodes[p])) {
                continue;
            }
        }
        let depth = chain.last().map_or(0, |c| c.2 + 1);
        out.push((i, depth, parent));
        chain.push((n.depth, i, depth));
    }
    out
}

fn worth_showing(n: &Node, parent: Option<&Node>) -> bool {
    let Some(p) = parent else { return true };
    if n.focused && n.ct != PANE {
        return true;
    }
    match n.ct {
        SEPARATOR | THUMB => false,
        TEXT => {
            let repeats_parent = p.name == n.name
                || (p.name.contains(&n.name)
                    && matches!(
                        p.ct,
                        BUTTON
                            | CHECKBOX
                            | RADIOBUTTON
                            | HYPERLINK
                            | MENUITEM
                            | LISTITEM
                            | TABITEM
                            | TREEITEM
                    ));
            !n.name.is_empty() && !repeats_parent
        }
        PANE | GROUP | CUSTOM | IMAGE | TITLEBAR | TABLE | WINDOW => {
            !n.name.is_empty() && n.name != p.name
                || n.scroll.is_some()
                || n.scrolls_sideways
                || n.patterns & (P_INVOKE | P_TOGGLE | P_EXPAND | P_SELECT | P_RANGE) != 0
        }
        _ => true,
    }
}

/// The action a control type always offers, which is not worth repeating per line.
fn usual_patterns(ct: i32) -> u16 {
    match ct {
        BUTTON | HYPERLINK => P_INVOKE | P_VALUE,
        MENUITEM => P_INVOKE,
        SPLITBUTTON => P_INVOKE | P_EXPAND,
        CHECKBOX => P_TOGGLE | P_INVOKE,
        EDIT | DOCUMENT => P_VALUE,
        COMBOBOX => P_VALUE | P_EXPAND,
        RADIOBUTTON | LISTITEM | TABITEM => P_SELECT | P_INVOKE,
        TREEITEM => P_SELECT | P_EXPAND,
        SLIDER | PROGRESSBAR => P_RANGE | P_VALUE,
        _ => 0,
    }
}

/// Everything about a node except index and position.
pub fn describe(n: &Node, detailed: bool) -> String {
    let mut s = control_type_name(n.ct).to_string();
    if !n.name.is_empty() {
        s.push_str(" \"");
        s.extend(n.name.chars().take(VALUE_CHARS));
        s.push('"');
    }
    if detailed && !n.aid.is_empty() {
        s.push_str(" #");
        s.push_str(&n.aid);
    }
    let shows_value = matches!(n.ct, EDIT | COMBOBOX | DOCUMENT | SLIDER | PROGRESSBAR)
        || (n.patterns & P_VALUE != 0 && !n.read_only)
        || n.patterns & P_RANGE != 0;
    if n.password {
        s.push_str(" (password)");
    } else if shows_value && !n.value.is_empty() && n.value != n.name && n.ct != HYPERLINK {
        let value = clean(&n.value);
        s.push_str("=\"");
        s.extend(value.chars().take(VALUE_CHARS));
        if value.chars().count() > VALUE_CHARS {
            s.push('…');
        }
        s.push('"');
    }
    match n.toggle {
        Some(1) => s.push_str(" checked"),
        Some(0) if matches!(n.ct, CHECKBOX | RADIOBUTTON | MENUITEM) => s.push_str(" unchecked"),
        Some(2) => s.push_str(" mixed"),
        _ => {}
    }
    match n.expand {
        Some(0) => s.push_str(" collapsed"),
        Some(1) | Some(2) => s.push_str(" expanded"),
        _ => {}
    }
    if n.selected {
        s.push_str(" selected");
    }
    if n.focused {
        s.push_str(" (focused)");
    }
    if !n.enabled {
        s.push_str(" (disabled)");
    }
    if let Some(p) = n.scroll {
        s.push_str(&format!(" scrolled {p}%"));
    }
    if n.offscreen {
        s.push_str(" (offscreen)");
    }
    let hidden = if detailed {
        0
    } else {
        // A read-only value only says "this has text", which the line already shows.
        usual_patterns(n.ct) | P_SCROLLITEM | if n.read_only { P_VALUE } else { 0 }
    };
    let extra: Vec<&str> = PATTERNS
        .iter()
        .filter(|(_, bit, _)| n.patterns & !hidden & bit != 0)
        .filter(|(_, bit, _)| {
            *bit != P_SCROLL || detailed || n.scroll.is_some() || n.scrolls_sideways
        })
        .map(|p| p.2)
        .collect();
    if !extra.is_empty() {
        s.push_str(" {");
        s.push_str(&extra.join(","));
        s.push('}');
    }
    s
}

pub fn is_actionable(n: &Node) -> bool {
    n.enabled && n.patterns & (P_INVOKE | P_TOGGLE | P_EXPAND | P_SELECT | P_RANGE) != 0
        || matches!(
            n.ct,
            BUTTON
                | CHECKBOX
                | COMBOBOX
                | EDIT
                | HYPERLINK
                | LISTITEM
                | MENUITEM
                | RADIOBUTTON
                | SLIDER
                | TABITEM
                | TREEITEM
                | SPLITBUTTON
        )
}

/// Take a snapshot of a window's controls and give every listed control an index that
/// stays the same for as long as the control exists.
pub fn snapshot(hwnd: Option<HWND>, opts: &Options) -> Result<Snapshot, String> {
    let (nodes, cut) = read(hwnd, opts)?;
    crate::uia::new_look();
    let id = hwnd.map_or(0, winutil::id_from_hwnd);
    let mut picked = select(&nodes, opts);
    let total = picked.len();
    picked.truncate(opts.max_elements.max(1));
    let mut index_of: HashMap<usize, usize> = HashMap::new();
    let mut shown = Vec::with_capacity(picked.len());
    let mut focused = None;
    for (i, depth, parent) in picked {
        let n = &nodes[i];
        let index = register(id, n);
        index_of.insert(i, index);
        let text = describe(n, opts.detailed);
        if n.focused {
            focused = Some((i, format!("[{index}] {text}")));
        }
        shown.push(Shown {
            index,
            depth,
            parent: parent.and_then(|p| index_of.get(&p).copied()),
            text,
            visible: n.visible,
            actionable: is_actionable(n),
        });
    }
    let mut note = None;
    if total > shown.len() {
        note = Some(format!(
            "... (truncated: {} of {total} controls shown; raise max_elements or use find_elements)",
            shown.len()
        ));
    } else if let Some(why) = cut {
        note = Some(format!("... (truncated: {why})"));
    }
    let (selected_text, document_text) = match &focused {
        Some((i, _)) if !nodes[*i].password => focused_text(&nodes[*i]),
        _ => (None, None),
    };
    Ok(Snapshot {
        hwnd: id,
        shown,
        note,
        focused: focused.map(|f| f.1),
        selected_text,
        document_text,
    })
}

/// Selection and text of the focused control, bounded.
fn focused_text(n: &Node) -> (Option<String>, Option<String>) {
    const CAP: i32 = 2000;
    let Some(e) = n.elem.as_ref().filter(|_| matches!(n.ct, EDIT | DOCUMENT)) else {
        return (None, None);
    };
    unsafe {
        let Ok(tp) = e.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) else {
            return (None, None);
        };
        let nonempty = |s: String| {
            let t = s.trim().to_string();
            (!t.is_empty()).then_some(t)
        };
        let selected = tp
            .GetSelection()
            .ok()
            .and_then(|r| r.GetElement(0).ok())
            .and_then(|r| r.GetText(200).ok())
            .and_then(|s| nonempty(s.display().to_string()));
        // A page's text is already in the tree, and short values are on the control's line.
        let document = (!n.web)
            .then(|| tp.DocumentRange().ok())
            .flatten()
            .and_then(|r| r.GetText(CAP).ok())
            .and_then(|s| nonempty(s.display().to_string()))
            .filter(|s| s.chars().count() > VALUE_CHARS || s.contains(['\n', '\r']));
        (selected, document)
    }
}

impl Snapshot {
    /// The indented tree. `at` maps a screen point to the coordinates `click` takes.
    pub fn tree(&self, at: impl Fn(i32, i32) -> (i32, i32)) -> String {
        let mut out = String::new();
        for s in &self.shown {
            for _ in 0..s.depth {
                out.push(' ');
            }
            line(&mut out, s, &at);
        }
        if let Some(n) = &self.note {
            out.push_str(n);
            out.push('\n');
        }
        out.truncate(out.trim_end().len());
        out
    }

    /// Lines that differ from the previous snapshot of this window, or `None` when there
    /// is no previous one or a full listing would be about as short.
    pub fn changes(&self, at: impl Fn(i32, i32) -> (i32, i32)) -> Option<String> {
        let before = LAST.with(|l| l.borrow().get(&self.hwnd).cloned())?;
        let text = diff(&before, &self.shown, &at);
        let full = self.tree(&at).len();
        (text.len() < 200 || text.len() * 10 < full * 7).then_some(text)
    }

    /// Make this the snapshot later `changes` calls compare with.
    pub fn remember(&self) {
        LAST.with(|l| {
            let mut l = l.borrow_mut();
            if l.len() >= 64 && !l.contains_key(&self.hwnd) {
                l.clear();
            }
            l.insert(self.hwnd, self.shown.clone());
        });
    }

    /// Equal for two snapshots that show the same controls in the same places.
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for s in &self.shown {
            (s.index, &s.text, s.visible).hash(&mut h);
        }
        h.finish()
    }

    /// Numbered boxes for a marked screenshot: (index, left, top, width, height).
    pub fn marks(&self) -> Vec<(i64, i32, i32, i32, i32)> {
        self.shown
            .iter()
            .filter(|s| s.actionable)
            .filter_map(|s| {
                let (l, t, r, b) = s.visible?;
                Some((s.index as i64, l, t, r - l, b - t))
            })
            .collect()
    }
}

fn line(out: &mut String, s: &Shown, at: &impl Fn(i32, i32) -> (i32, i32)) {
    out.push_str(&format!("[{}] {}", s.index, s.text));
    if let Some((l, t, r, b)) = s.visible {
        let (x, y) = at((l + r) / 2, (t + b) / 2);
        out.push_str(&format!(" @{x},{y}"));
    }
    out.push('\n');
}

/// `+` new, `~` changed and `-` gone controls between two snapshots.
fn diff(before: &[Shown], now: &[Shown], at: &impl Fn(i32, i32) -> (i32, i32)) -> String {
    let old: HashMap<usize, &Shown> = before.iter().map(|s| (s.index, s)).collect();
    let current: HashSet<usize> = now.iter().map(|s| s.index).collect();
    let mut out = String::new();
    let (mut same, mut moved) = (0, 0);
    let mut added: HashSet<usize> = HashSet::new();
    for s in now {
        match old.get(&s.index) {
            None => {
                out.push_str("+ ");
                // A new control below another new one is placed by its indentation.
                match s.parent {
                    Some(p) if added.contains(&p) => out.push_str("  "),
                    Some(p) => out.push_str(&format!("in [{p}]: ")),
                    None => {}
                }
                line(&mut out, s, at);
                added.insert(s.index);
            }
            Some(o) if o.text != s.text => {
                out.push_str("~ ");
                line(&mut out, s, at);
            }
            Some(o) => {
                same += 1;
                moved += usize::from(o.visible != s.visible);
            }
        }
    }
    let gone: Vec<&Shown> = before
        .iter()
        .filter(|s| !current.contains(&s.index))
        .collect();
    if !gone.is_empty() {
        out.push_str("- ");
        let names: Vec<String> = gone
            .iter()
            .take(12)
            .map(|s| {
                format!(
                    "[{}] {}",
                    s.index,
                    s.text.chars().take(40).collect::<String>()
                )
            })
            .collect();
        out.push_str(&names.join("; "));
        if gone.len() > 12 {
            out.push_str(&format!("; and {} more", gone.len() - 12));
        }
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("no control changed\n");
    }
    out.push_str(&format!("{same} unchanged"));
    if moved > 0 {
        out.push_str(&format!(" ({moved} moved; their indexes still work)"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(depth: usize, ct: i32, name: &str) -> Node {
        Node {
            depth,
            ct,
            name: name.into(),
            enabled: true,
            visible: Some((0, 0, 10, 10)),
            ..Default::default()
        }
    }
    fn opts(detailed: bool) -> Options {
        Options {
            max_elements: 100,
            max_depth: 60,
            detailed,
            include_offscreen: false,
        }
    }
    fn shown(index: usize, text: &str) -> Shown {
        Shown {
            index,
            depth: 1,
            parent: Some(0),
            text: text.into(),
            visible: Some((0, 0, 10, 10)),
            actionable: true,
        }
    }
    const HERE: fn(i32, i32) -> (i32, i32) = |x, y| (x, y);

    #[test]
    fn unnamed_containers_vanish_and_children_move_up() {
        let nodes = vec![
            node(0, WINDOW, "App"),
            node(1, PANE, ""),
            node(2, GROUP, ""),
            node(3, BUTTON, "Save"),
            node(4, TEXT, "Save"),
            node(1, TEXT, "Ready"),
        ];
        let kept: Vec<(usize, usize)> = select(&nodes, &opts(false))
            .iter()
            .map(|k| (k.0, k.1))
            .collect();
        assert_eq!(kept, [(0, 0), (3, 1), (5, 1)]);
        assert_eq!(select(&nodes, &opts(true)).len(), nodes.len());
    }

    #[test]
    fn scrollable_unnamed_pane_is_kept_with_its_position() {
        let mut pane = node(1, PANE, "");
        pane.patterns = P_SCROLL;
        pane.scroll = Some(40);
        let nodes = vec![node(0, WINDOW, "App"), pane];
        assert_eq!(select(&nodes, &opts(false)).len(), 2);
        assert_eq!(describe(&nodes[1], false), "Pane scrolled 40% {scroll}");
    }

    #[test]
    fn password_values_are_never_described() {
        let mut n = node(1, EDIT, "Password");
        n.password = true;
        n.patterns = P_VALUE;
        n.value = "hunter2".into();
        for detailed in [false, true] {
            assert!(!describe(&n, detailed).contains("hunter2"));
        }
        assert_eq!(describe(&n, false), "Edit \"Password\" (password)");
    }

    #[test]
    fn states_and_only_unusual_actions_are_listed() {
        let mut n = node(1, CHECKBOX, "Wrap");
        n.patterns = P_TOGGLE | P_SCROLLITEM;
        n.toggle = Some(1);
        assert_eq!(describe(&n, false), "CheckBox \"Wrap\" checked");
        assert_eq!(
            describe(&n, true),
            "CheckBox \"Wrap\" checked {toggle,scrollitem}"
        );
        let mut n = node(1, TEXT, "More");
        n.patterns = P_INVOKE;
        n.enabled = false;
        assert_eq!(describe(&n, false), "Text \"More\" (disabled) {invoke}");
    }

    #[test]
    fn diff_reports_added_changed_and_gone() {
        let before = [
            shown(1, "Button \"A\""),
            shown(2, "Text \"Idle\""),
            shown(3, "Edit"),
        ];
        let mut moved = shown(1, "Button \"A\"");
        moved.visible = Some((5, 5, 20, 20));
        let now = [moved, shown(2, "Text \"Done\""), shown(9, "Button \"New\"")];
        let d = diff(&before, &now, &HERE);
        assert!(d.contains("~ [2] Text \"Done\" @5,5"), "{d}");
        assert!(d.contains("+ in [0]: [9] Button \"New\""), "{d}");
        assert!(d.contains("- [3] Edit"), "{d}");
        assert!(
            d.ends_with("1 unchanged (1 moved; their indexes still work)"),
            "{d}"
        );
    }

    #[test]
    fn diff_of_identical_snapshots_says_so() {
        let a = [shown(1, "Button \"A\"")];
        assert_eq!(diff(&a, &a, &HERE), "no control changed\n1 unchanged");
    }

    #[test]
    fn names_stay_on_one_line() {
        assert_eq!(clean("  a\r\n b\tc "), "a b c");
    }
}
