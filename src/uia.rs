//! UI Automation access: the element registry behind `[index]`, and actions on it.
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::core::{BSTR, Interface};

use crate::tree::{self, Fetch, Node, Rect};
use crate::winutil;

/// UIA_E_TIMEOUT
pub const UIA_TIMEOUT: i32 = 0x8013_1505_u32 as i32;
const REGISTRY_LIMIT: usize = 20_000;

/// One indexed element, as it was last shown to the agent.
struct Entry {
    hwnd: i64,
    elem: IUIAutomationElement,
    ct: i32,
    name: String,
    aid: String,
    rect: Option<Rect>,
    visible: Option<Rect>,
    key: Option<(i64, Vec<i32>)>,
    /// The look this control was last part of.
    look: u64,
}

/// Window, type, name and bounds.
type Place = (i64, i32, String, Rect);

impl Entry {
    fn place(&self) -> Option<Place> {
        Some((self.hwnd, self.ct, self.name.clone(), self.rect?))
    }
}

#[derive(Default)]
struct Registry {
    entries: HashMap<usize, Entry>,
    by_id: HashMap<(i64, Vec<i32>), usize>,
    by_place: HashMap<Place, usize>,
    order: VecDeque<usize>,
    look: u64,
}

impl Registry {
    fn forget_place(&mut self, place: Option<Place>, index: usize) {
        if let Some(p) = place
            && self.by_place.get(&p) == Some(&index)
        {
            self.by_place.remove(&p);
        }
    }
}

/// Start a new reading of a window. Within one look every control gets its own index.
pub fn new_look() {
    REGISTRY.with(|r| r.borrow_mut().look += 1);
}

/// Indexes are never reused, even when the automation thread is replaced, so an old
/// index can only ever mean the control it was given to.
static NEXT_INDEX: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static AUTOMATION: RefCell<Option<IUIAutomation>> = const { RefCell::new(None) };
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::default());
}

pub fn automation() -> Result<IUIAutomation, String> {
    AUTOMATION.with(|cell| {
        if let Some(a) = cell.borrow().as_ref() {
            return Ok(a.clone());
        }
        let auto: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
                .map_err(|e| format!("CoCreateInstance(CUIAutomation) failed: {e}"))?
        };
        // Without limits one frozen app blocks every call for 20 seconds or more.
        if let Ok(a2) = auto.cast::<IUIAutomation2>() {
            unsafe {
                let _ = a2.SetConnectionTimeout(2_000);
                let _ = a2.SetTransactionTimeout(6_000);
            }
        }
        *cell.borrow_mut() = Some(auto.clone());
        Ok(auto)
    })
}

pub fn not_null<T: Interface>(obj: &T) -> bool {
    !obj.as_raw().is_null()
}

pub fn control_type_name(id: i32) -> &'static str {
    match id {
        50000 => "Button",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "Control",
    }
}

fn control_type_id(name: &str) -> Option<i32> {
    match name
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '_', '-'], "")
        .as_str()
    {
        "button" => Some(50000),
        "checkbox" => Some(50002),
        "combobox" => Some(50003),
        "edit" | "textbox" => Some(50004),
        "hyperlink" | "link" => Some(50005),
        "image" => Some(50006),
        "listitem" => Some(50007),
        "list" => Some(50008),
        "menu" => Some(50009),
        "menubar" => Some(50010),
        "menuitem" => Some(50011),
        "progressbar" => Some(50012),
        "radiobutton" => Some(50013),
        "scrollbar" => Some(50014),
        "slider" => Some(50015),
        "spinner" => Some(50016),
        "statusbar" => Some(50017),
        "tab" => Some(50018),
        "tabitem" => Some(50019),
        "text" => Some(50020),
        "toolbar" => Some(50021),
        "tooltip" => Some(50022),
        "tree" => Some(50023),
        "treeitem" => Some(50024),
        "custom" => Some(50025),
        "group" => Some(50026),
        "thumb" => Some(50027),
        "datagrid" => Some(50028),
        "dataitem" => Some(50029),
        "document" => Some(50030),
        "splitbutton" => Some(50031),
        "window" => Some(50032),
        "pane" => Some(50033),
        "header" => Some(50034),
        "headeritem" => Some(50035),
        "table" => Some(50036),
        "titlebar" => Some(50037),
        "separator" => Some(50038),
        "semanticzoom" => Some(50039),
        "appbar" => Some(50040),
        _ => None,
    }
}

/// The index of a control: the one it already has, or a new one.
///
/// Some apps hand out a new identity for the same control on every read (WinForms list
/// rows, WPF system menus). Such a control keeps its index while its type, name and bounds
/// stay the same.
pub fn register(hwnd: i64, n: &Node) -> usize {
    let Some(elem) = n.elem.clone() else {
        return NEXT_INDEX.fetch_add(1, Ordering::Relaxed);
    };
    REGISTRY.with(|r| {
        let mut r = r.borrow_mut();
        let key = (!n.rid.is_empty()).then(|| (hwnd, n.rid.clone()));
        let known = key.as_ref().and_then(|k| r.by_id.get(k).copied());
        // Lists recycle elements for new rows; a different type means a new control.
        let known = known.filter(|i| r.entries.get(i).is_some_and(|e| e.ct == n.ct));
        let place = n.rect.map(|b| (hwnd, n.ct, n.name.clone(), b));
        let known = known.or_else(|| {
            let i = *r.by_place.get(place.as_ref()?)?;
            r.entries.get(&i).filter(|e| e.look < r.look).map(|_| i)
        });
        let index = known.unwrap_or_else(|| {
            let i = NEXT_INDEX.fetch_add(1, Ordering::Relaxed);
            r.order.push_back(i);
            i
        });
        if let Some(k) = &key {
            r.by_id.insert(k.clone(), index);
        }
        let look = r.look;
        let old = r.entries.insert(
            index,
            Entry {
                hwnd,
                elem,
                ct: n.ct,
                name: n.name.clone(),
                aid: n.aid.clone(),
                rect: n.rect,
                visible: n.visible,
                key,
                look,
            },
        );
        r.forget_place(old.and_then(|e| e.place()), index);
        if let Some(p) = place {
            r.by_place.insert(p, index);
        }
        while r.entries.len() > REGISTRY_LIMIT {
            let Some(old) = r.order.pop_front() else {
                break;
            };
            let Some(gone) = r.entries.remove(&old) else {
                continue;
            };
            r.forget_place(gone.place(), old);
            if let Some(k) = gone.key
                && r.by_id.get(&k) == Some(&old)
            {
                r.by_id.remove(&k);
            }
        }
        index
    })
}

/// A control that was checked against the live app just now.
pub struct Live {
    pub elem: IUIAutomationElement,
    pub node: Node,
    pub hwnd: i64,
    visible_then: Option<Rect>,
    rect_then: Option<Rect>,
}

/// Every action goes through a `Live`, which is dropped right after it.
impl Drop for Live {
    fn drop(&mut self) {
        crate::mirror::touch();
    }
}

impl Live {
    /// Where to click: the middle of the part that is visible inside its window.
    pub fn point(&self) -> Option<(i32, i32)> {
        let rect = self.node.rect?;
        if self.node.offscreen {
            return None;
        }
        let area = if self.rect_then == Some(rect) && self.visible_then.is_some() {
            self.visible_then?
        } else if let Some(w) = winutil::window_rect(winutil::hwnd_from_id(self.hwnd)) {
            // Popups may reach outside their owner window.
            let r = (
                rect.0.max(w.0),
                rect.1.max(w.1),
                rect.2.min(w.2),
                rect.3.min(w.3),
            );
            if r.2 > r.0 && r.3 > r.1 { r } else { rect }
        } else {
            rect
        };
        Some(((area.0 + area.2) / 2, (area.1 + area.3) / 2))
    }
}

/// The window an index belongs to (0 for a desktop-wide listing).
pub fn window_of(index: usize) -> Option<i64> {
    REGISTRY.with(|r| r.borrow().entries.get(&index).map(|e| e.hwnd))
}

fn label(ct: i32, name: &str) -> String {
    let short: String = name.chars().take(60).collect();
    format!("{} \"{short}\"", control_type_name(ct))
}

/// Look an index up and make sure it still is the control the agent saw.
pub fn resolve(index: usize) -> Result<Live, String> {
    let auto = automation()?;
    let one = tree::request(&auto, Fetch::Element)?;
    let (elem, ct, name, aid, hwnd, rect, visible) = REGISTRY.with(|r| {
        let r = r.borrow();
        let e = r.entries.get(&index).ok_or_else(|| {
            format!("unknown element_index {index}; call observe or find_elements first")
        })?;
        Ok::<_, String>((
            e.elem.clone(),
            e.ct,
            e.name.clone(),
            e.aid.clone(),
            e.hwnd,
            e.rect,
            e.visible,
        ))
    })?;
    let window = winutil::hwnd_from_id(hwnd);
    if hwnd != 0 {
        if !winutil::is_window(window) {
            return Err(format!("element [{index}] is gone: its window was closed"));
        }
        crate::blocklist::allow(window)?;
        if winutil::is_hung(window) {
            return Err("the window is not responding; wait and try again".into());
        }
    }
    let fresh = match unsafe { elem.BuildUpdatedCache(&one) } {
        Ok(f) if not_null(&f) => tree::read_node(&f, 0),
        Err(e) if e.code().0 == UIA_TIMEOUT => {
            return Err("the app did not answer in time; wait and try again".into());
        }
        _ => {
            // Apps often rebuild a control in place. Accept its replacement only when
            // exactly one control has the same type, name and id.
            let again = (hwnd != 0 && !(name.is_empty() && aid.is_empty()))
                .then(|| find_twin(&auto, &one, window, ct, &name, &aid))
                .flatten()
                .ok_or_else(|| {
                    format!(
                        "element [{index}] {} no longer exists; observe again",
                        label(ct, &name)
                    )
                })?;
            tree::read_node(&again, 0)
        }
    };
    let elem = fresh.elem.clone().ok_or("element could not be read")?;
    let changed = fresh.ct != ct || fresh.name != name;
    REGISTRY.with(|r| {
        if let Some(e) = r.borrow_mut().entries.get_mut(&index) {
            e.elem = elem.clone();
            e.ct = fresh.ct;
            e.name = fresh.name.clone();
        }
    });
    if changed {
        return Err(format!(
            "element [{index}] was {} but is now {}; nothing was done. Repeat the call if that is \
             still what you want, or observe again",
            label(ct, &name),
            label(fresh.ct, &fresh.name)
        ));
    }
    Ok(Live {
        elem,
        node: fresh,
        hwnd,
        visible_then: visible,
        rect_then: rect,
    })
}

fn find_twin(
    auto: &IUIAutomation,
    one: &IUIAutomationCacheRequest,
    window: HWND,
    ct: i32,
    name: &str,
    aid: &str,
) -> Option<IUIAutomationElement> {
    unsafe {
        let root = auto.ElementFromHandle(window).ok()?;
        let is = |id, v: VARIANT| auto.CreatePropertyCondition(id, &v).ok();
        let mut cond = is(UIA_ControlTypePropertyId, VARIANT::from(ct))?;
        for (id, text) in [
            (UIA_NamePropertyId, name),
            (UIA_AutomationIdPropertyId, aid),
        ] {
            if !text.is_empty() {
                let c = is(id, VARIANT::from(BSTR::from(text)))?;
                cond = auto.CreateAndCondition(&cond, &c).ok()?;
            }
        }
        let found = root
            .FindAllBuildCache(TreeScope_Descendants, &cond, one)
            .ok()?;
        (found.Length().ok()? == 1)
            .then(|| found.GetElement(0).ok())
            .flatten()
    }
}

fn node_json(n: &Node) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "control_type": control_type_name(n.ct),
        "name": n.name,
        "enabled": n.enabled,
    });
    if !n.aid.is_empty() {
        obj["automation_id"] = n.aid.clone().into();
    }
    if let Some((l, t, r, b)) = n.rect {
        obj["bounds"] = serde_json::json!({ "x": l, "y": t, "width": r - l, "height": b - t });
        obj["center"] = serde_json::json!({ "x": (l + r) / 2, "y": (t + b) / 2 });
    }
    obj
}

/// What `find_elements` looks for.
#[derive(Clone, Default)]
pub struct Query {
    /// Lowercase name substring.
    pub name: Option<String>,
    /// Lowercase control type substring, or an exact type.
    pub control_type: Option<String>,
}

impl Query {
    pub fn new(name: Option<&str>, control_type: Option<&str>) -> Self {
        let norm = |s: Option<&str>| {
            s.map(|s| {
                s.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase()
            })
            .filter(|s| !s.is_empty())
        };
        Query {
            name: norm(name),
            control_type: norm(control_type),
        }
    }

    pub fn matches(&self, n: &Node) -> bool {
        let type_ok = self.control_type.as_deref().is_none_or(|t| {
            control_type_id(t) == Some(n.ct) || control_type_name(n.ct).to_lowercase().contains(t)
        });
        type_ok
            && self
                .name
                .as_deref()
                .is_none_or(|q| n.name.to_lowercase().contains(q))
    }

    /// 0 for an exact name, 1 for a prefix, 2 for any other match.
    pub fn rank(&self, n: &Node) -> u8 {
        let Some(q) = self.name.as_deref() else {
            return 0;
        };
        let name = n.name.to_lowercase();
        if name == q {
            0
        } else if name.starts_with(q) {
            1
        } else {
            2
        }
    }
}

pub const FIND: tree::Options = tree::Options {
    max_elements: usize::MAX,
    max_depth: 60,
    detailed: false,
    include_offscreen: false,
};

/// Matching controls that are visible now, best name match first.
pub fn find_visible(hwnd: HWND, q: &Query) -> Result<Vec<Node>, String> {
    let (nodes, _) = tree::read(Some(hwnd), &FIND)?;
    let mut hits: Vec<Node> = nodes.into_iter().filter(|n| q.matches(n)).collect();
    // A label and the control it names often match together; prefer what can be used.
    hits.sort_by_key(|n| (q.rank(n), n.patterns == 0));
    Ok(hits)
}

/// Search the whole window, including what is scrolled out of view.
pub fn find_anywhere(hwnd: HWND, q: &Query) -> Result<Vec<Node>, String> {
    let auto = automation()?;
    let one = tree::request(&auto, Fetch::Element)?;
    let search = || -> windows::core::Result<IUIAutomationElementArray> {
        unsafe {
            let root = auto.ElementFromHandle(hwnd)?;
            let mut cond = auto.ControlViewCondition()?;
            if let Some(name) = &q.name {
                let c = auto.CreatePropertyConditionEx(
                    UIA_NamePropertyId,
                    &VARIANT::from(BSTR::from(name.as_str())),
                    PropertyConditionFlags(
                        PropertyConditionFlags_IgnoreCase.0
                            | PropertyConditionFlags_MatchSubstring.0,
                    ),
                )?;
                cond = auto.CreateAndCondition(&cond, &c)?;
            }
            if let Some(ct) = q.control_type.as_deref().and_then(control_type_id) {
                let c =
                    auto.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(ct))?;
                cond = auto.CreateAndCondition(&cond, &c)?;
            }
            root.FindAllBuildCache(TreeScope_Subtree, &cond, &one)
        }
    };
    let mut hits: Vec<Node> = match search() {
        Ok(found) => (0..unsafe { found.Length() }.unwrap_or(0).min(2000))
            .filter_map(|i| unsafe { found.GetElement(i) }.ok())
            .map(|e| tree::read_node(&e, 0))
            .filter(|n| q.matches(n))
            .collect(),
        // Substring conditions need Windows 10 1809; older systems filter here.
        Err(_) => {
            let all = tree::Options {
                include_offscreen: true,
                ..FIND
            };
            let (nodes, _) = tree::read(Some(hwnd), &all)?;
            nodes.into_iter().filter(|n| q.matches(n)).collect()
        }
    };
    hits.sort_by_key(|n| q.rank(n));
    Ok(hits)
}

/// Search a window for controls by name and type (case-insensitive substrings). Visible
/// controls answer in milliseconds; the rest of the window is searched only when nothing
/// visible matches or `include_offscreen` asks for it.
pub fn find_elements(
    hwnd: HWND,
    q: &Query,
    max_results: usize,
    include_offscreen: bool,
) -> Result<serde_json::Value, String> {
    let mut hits = if include_offscreen {
        Vec::new()
    } else {
        find_visible(hwnd, q)?
    };
    let visible_only = !hits.is_empty();
    if !visible_only {
        hits = find_anywhere(hwnd, q)?;
    }
    let id = winutil::id_from_hwnd(hwnd);
    new_look();
    let total = hits.len();
    let elements: Vec<serde_json::Value> = hits
        .iter()
        .take(max_results)
        .map(|n| {
            let mut d = node_json(n);
            d["index"] = register(id, n).into();
            if n.offscreen {
                d["offscreen"] = true.into();
            }
            d
        })
        .collect();
    let mut out = serde_json::json!({ "count": elements.len(), "elements": elements });
    if total > max_results {
        out["total"] = total.into();
    }
    if visible_only {
        out["scope"] = "visible controls; pass include_offscreen=true to search the rest".into();
    }
    Ok(out)
}

/// The element that currently has keyboard focus, as JSON.
pub fn focused_element() -> Result<serde_json::Value, String> {
    let auto = automation()?;
    let one = tree::request(&auto, Fetch::Element)?;
    let f = unsafe { auto.GetFocusedElementBuildCache(&one) }
        .map_err(|e| format!("GetFocusedElement failed: {e}"))?;
    if !not_null(&f) {
        return Err("no focused element".into());
    }
    Ok(node_json(&tree::read_node(&f, 0)))
}

/// The element at a screen point, as JSON.
pub fn element_at_point(x: i32, y: i32) -> Result<serde_json::Value, String> {
    let auto = automation()?;
    let one = tree::request(&auto, Fetch::Element)?;
    let pt = windows::Win32::Foundation::POINT { x, y };
    let e = unsafe { auto.ElementFromPointBuildCache(pt, &one) }
        .map_err(|e| format!("ElementFromPoint failed: {e}"))?;
    if !not_null(&e) {
        return Err("no element at point".into());
    }
    Ok(node_json(&tree::read_node(&e, 0)))
}

fn pattern<T: Interface>(e: &IUIAutomationElement, id: UIA_PATTERN_ID) -> Option<T> {
    unsafe { e.GetCurrentPatternAs::<T>(id) }
        .ok()
        .filter(not_null)
}

fn need_enabled(index: usize, live: &Live) -> Result<(), String> {
    if live.node.enabled {
        return Ok(());
    }
    Err(format!(
        "element [{index}] {} is disabled; nothing was done",
        label(live.node.ct, &live.node.name)
    ))
}

/// Get a control ready for a mouse click: checked, scrolled into view, focused. Returns
/// the screen point to click, or `None` when it has no place on screen.
pub fn prepare_click(index: usize) -> Result<Option<(i32, i32)>, String> {
    let mut live = resolve(index)?;
    need_enabled(index, &live)?;
    if live.point().is_none()
        && let Some(p) =
            pattern::<IUIAutomationScrollItemPattern>(&live.elem, UIA_ScrollItemPatternId)
        && unsafe { p.ScrollIntoView() }.is_ok()
    {
        std::thread::sleep(std::time::Duration::from_millis(80));
        live = resolve(index)?;
    }
    unsafe {
        let _ = live.elem.SetFocus();
    }
    Ok(live.point())
}

/// Set an editable element's value and report what the control holds afterwards.
pub fn set_value(index: usize, value: &str) -> Result<String, String> {
    let live = resolve(index)?;
    need_enabled(index, &live)?;
    let e = &live.elem;
    unsafe {
        let _ = e.SetFocus();
        if let Some(vp) = pattern::<IUIAutomationValuePattern>(e, UIA_ValuePatternId) {
            if live.node.read_only {
                return Err(format!("element [{index}] is read-only; nothing was done"));
            }
            vp.SetValue(&BSTR::from(value))
                .map_err(|err| format!("SetValue failed: {err}"))?;
            if live.node.password {
                return Ok(format!("Set element [{index}] (password, not read back)."));
            }
            let now = vp
                .CurrentValue()
                .map(|b| b.display().to_string())
                .unwrap_or_default();
            let plain = |s: &str| s.replace("\r\n", "\n").replace('\r', "\n");
            return Ok(if plain(&now) == plain(value) {
                format!("Set element [{index}]; the control now holds exactly that value.")
            } else {
                let short: String = now.chars().take(120).collect();
                format!(
                    "Set element [{index}], but the control now holds \"{short}\" instead of the \
                     requested value (it may limit, reformat or reject input)."
                )
            });
        }
        let numeric = value.trim().parse::<f64>().map_err(|_| {
            "element does not support ValuePattern; RangeValue needs a number".to_string()
        })?;
        set_range(e, numeric).map(|now| format!("Set element [{index}]; value is now {now}."))
    }
}

fn set_range(e: &IUIAutomationElement, value: f64) -> Result<f64, String> {
    let rp = pattern::<IUIAutomationRangeValuePattern>(e, UIA_RangeValuePatternId)
        .ok_or("element supports neither ValuePattern nor RangeValuePattern")?;
    unsafe {
        rp.SetValue(value)
            .map_err(|e| format!("RangeValue SetValue failed: {e}"))?;
        Ok(rp.CurrentValue().unwrap_or(value))
    }
}

/// Run a pattern call that may open a dialog. Some apps answer only once that dialog
/// closes, so a timeout there still means the action was delivered.
fn deliver(what: &str, r: windows::core::Result<()>) -> Result<(), String> {
    match r {
        Err(e) if e.code().0 == UIA_TIMEOUT => Ok(()),
        r => r.map_err(|e| format!("{what} failed: {e}")),
    }
}

/// Invoke an element's default action without the mouse.
pub fn invoke(index: usize) -> Result<String, String> {
    let live = resolve(index)?;
    need_enabled(index, &live)?;
    let ip = pattern::<IUIAutomationInvokePattern>(&live.elem, UIA_InvokePatternId)
        .ok_or("element does not support InvokePattern")?;
    deliver("Invoke", unsafe { ip.Invoke() })?;
    Ok(format!("Invoked element [{index}]."))
}

/// The action a control offers: invoke, else toggle, select, expand or its MSAA default.
pub fn default_action(index: usize) -> Result<String, String> {
    let live = resolve(index)?;
    need_enabled(index, &live)?;
    let has = |bit| live.node.patterns & bit != 0;
    // Old check boxes offer both; only toggling reports the new state.
    let check_box = has(tree::P_TOGGLE) && live.node.ct == UIA_CheckBoxControlTypeId.0;
    if has(tree::P_INVOKE) && !check_box {
        return invoke(index);
    }
    let action = if has(tree::P_TOGGLE) {
        "toggle"
    } else if has(tree::P_SELECT) {
        "select"
    } else if has(tree::P_EXPAND) {
        if live.node.expand == Some(0) {
            "expand"
        } else {
            "collapse"
        }
    } else {
        let legacy = pattern::<IUIAutomationLegacyIAccessiblePattern>(
            &live.elem,
            UIA_LegacyIAccessiblePatternId,
        )
        .filter(|p| unsafe { p.CurrentDefaultAction() }.is_ok_and(|a| !a.is_empty()))
        .ok_or("element offers no action; use click_element")?;
        deliver("default action", unsafe { legacy.DoDefaultAction() })?;
        return Ok(format!(
            "Performed the default action of element [{index}]."
        ));
    };
    perform_secondary(index, action)
}

/// Perform a named accessibility action and report the resulting state where there is one.
pub fn perform_secondary(index: usize, action: &str) -> Result<String, String> {
    let act = action.trim().to_ascii_lowercase();
    let live = resolve(index)?;
    let e = &live.elem;
    let scrolls = act.starts_with("scroll") || act == "raise" || act.starts_with("realize");
    if !scrolls {
        need_enabled(index, &live)?;
    }
    let done = |state: &str| Ok(format!("Performed '{action}' on element [{index}]{state}."));
    unsafe {
        match act.as_str() {
            "raise" => {
                let _ = e.SetFocus();
                done("")
            }
            "expand" | "collapse" => {
                let ec =
                    pattern::<IUIAutomationExpandCollapsePattern>(e, UIA_ExpandCollapsePatternId)
                        .ok_or("element does not support ExpandCollapse")?;
                if act == "expand" {
                    deliver("Expand", ec.Expand())?;
                } else {
                    deliver("Collapse", ec.Collapse())?;
                }
                done(match ec.CurrentExpandCollapseState() {
                    Ok(s) if s == ExpandCollapseState_Collapsed => "; it is now collapsed",
                    Ok(s) if s == ExpandCollapseState_Expanded => "; it is now expanded",
                    _ => "",
                })
            }
            "scroll up" | "scroll down" | "scroll left" | "scroll right" => {
                let sp = pattern::<IUIAutomationScrollPattern>(e, UIA_ScrollPatternId)
                    .ok_or("element does not support Scroll")?;
                let (h, v) = match act.as_str() {
                    "scroll up" => (ScrollAmount_NoAmount, ScrollAmount_LargeDecrement),
                    "scroll down" => (ScrollAmount_NoAmount, ScrollAmount_LargeIncrement),
                    "scroll left" => (ScrollAmount_LargeDecrement, ScrollAmount_NoAmount),
                    _ => (ScrollAmount_LargeIncrement, ScrollAmount_NoAmount),
                };
                sp.Scroll(h, v).map_err(|e| format!("Scroll failed: {e}"))?;
                match sp.CurrentVerticalScrollPercent() {
                    Ok(p) if v != ScrollAmount_NoAmount && p >= 0.0 => {
                        done(&format!("; now at {p:.0}%"))
                    }
                    _ => done(""),
                }
            }
            "scroll into view" | "scrollintoview" | "scroll_into_view" => {
                pattern::<IUIAutomationScrollItemPattern>(e, UIA_ScrollItemPatternId)
                    .ok_or("element does not support ScrollItem")?
                    .ScrollIntoView()
                    .map_err(|e| format!("ScrollIntoView failed: {e}"))?;
                done("")
            }
            "realize" | "virtualize" | "virtualized" => {
                pattern::<IUIAutomationVirtualizedItemPattern>(e, UIA_VirtualizedItemPatternId)
                    .ok_or("element does not support VirtualizedItem")?
                    .Realize()
                    .map_err(|e| format!("Realize failed: {e}"))?;
                done("")
            }
            _ if act.starts_with("range ") || act.starts_with("set range ") => {
                let value = act
                    .split_whitespace()
                    .last()
                    .and_then(|v| v.parse::<f64>().ok())
                    .ok_or_else(|| format!("invalid range value in action: {action}"))?;
                let now = set_range(e, value)?;
                done(&format!("; value is now {now}"))
            }
            "toggle" => {
                let tp = pattern::<IUIAutomationTogglePattern>(e, UIA_TogglePatternId)
                    .ok_or("element does not support Toggle")?;
                deliver("Toggle", tp.Toggle())?;
                done(match tp.CurrentToggleState() {
                    Ok(s) if s == ToggleState_On => "; it is now on",
                    Ok(s) if s == ToggleState_Off => "; it is now off",
                    _ => "",
                })
            }
            "select" => {
                let si =
                    pattern::<IUIAutomationSelectionItemPattern>(e, UIA_SelectionItemPatternId)
                        .ok_or("element does not support SelectionItem")?;
                deliver("Select", si.Select())?;
                done(match si.CurrentIsSelected() {
                    Ok(b) if b.as_bool() => "; it is now selected",
                    Ok(_) => "; but it does not report being selected",
                    _ => "",
                })
            }
            _ => Err(format!("unsupported secondary action: {action}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(ct: i32, name: &str) -> Node {
        Node {
            ct,
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn query_matches_names_and_types_loosely() {
        let q = Query::new(Some("  save   AS "), Some("Button"));
        assert!(q.matches(&node(50000, "Save As...")));
        assert!(!q.matches(&node(50000, "Save")));
        assert!(!q.matches(&node(50020, "Save as")));
        assert!(Query::new(None, Some("link")).matches(&node(50005, "x")));
        assert!(Query::new(None, Some("item")).matches(&node(50007, "x")));
        assert!(Query::new(Some(""), None).matches(&node(50007, "x")));
    }

    #[test]
    fn exact_names_rank_first() {
        let q = Query::new(Some("open"), None);
        let ranks = ["Open", "Open file", "Reopen"].map(|n| q.rank(&node(50000, n)));
        assert_eq!(ranks, [0, 1, 2]);
    }

    #[test]
    fn unknown_index_is_an_error() {
        assert!(
            resolve(usize::MAX)
                .err()
                .unwrap()
                .contains("unknown element_index")
        );
    }
}
