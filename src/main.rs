use opencontrol::{
    agent::{self, Aim, Condition, Do, Look, Step},
    blocklist, capture, desktop, input, installed, interrupt, mirror, ocr, redact, sys, uia,
    vision, winutil,
    worker::{self, Worker},
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::ErrorCode;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
    Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

/// Kept short on purpose: some clients cut instructions at 2 KB.
const INSTRUCTIONS: &str = "Full control of a Windows computer. Core loop:
\
1. list_windows, then observe(window_handle): a screenshot plus every visible control as one line: \
[index] Type \"name\"=\"value\" states @x,y. An index stays valid while its control exists, even \
after new observes.
\
2. act(steps) does several actions in one call (click, set_value, type, key, invoke, scroll, \
wait_for), addressing controls by index or by name, waits until the window has settled and returns \
only what changed. Prefer it over separate calls plus another observe.
\
3. Single actions: click_element, set_element_value, invoke_element. The last two need no mouse and \
no focus.
\
4. No useful controls (games, canvas)? Click by coordinates, use find_text (OCR) or \
find_image_on_screen.
\
Every x,y in a result, in the tree and in 'click' fields is in pixels of the latest screenshot and \
goes straight into click/move/drag/scroll. Use wait_for instead of fixed waits.
\
The user can stop you at any time with the physical Escape key.";

#[derive(Clone)]
struct Cu {
    worker: Worker,
    tool_router: Arc<ToolRouter<Cu>>,
    tools: Arc<Vec<Tool>>,
    // User-defined application blocklist (redaction + access control). Loaded
    // once at startup and never mutated by the AI.
    blocklist: Arc<blocklist::Blocklist>,
}

// ---- result helpers --------------------------------------------------------
fn mcp_err(msg: impl Into<String>) -> McpError {
    let msg = msg.into();
    // The agent hears about the stop here, so the next call must not repeat it.
    if msg == interrupt::INTERRUPT_MSG {
        interrupt::clear_interrupt();
        input::release_held_buttons();
    }
    McpError {
        code: ErrorCode(-32603),
        message: Cow::from(msg),
        data: None,
    }
}
/// Error returned when a tool targets an application the user has blocked.
fn blocked_err() -> McpError {
    mcp_err(blocklist::BLOCKED_MSG)
}
fn text_ok(s: impl Into<String>) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![ContentBlock::text(s.into())]))
}
fn json_ok(v: &Value) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![ContentBlock::text(
        v.to_string(),
    )]))
}
fn seen_ok(seen: agent::Seen) -> Result<CallToolResult, McpError> {
    let mut parts = vec![ContentBlock::text(seen.text)];
    if let Some((b64, mime)) = seen.image {
        parts.push(ContentBlock::image(b64, mime));
    }
    Ok(CallToolResult::success(parts))
}
fn is_detailed(format: &Option<String>) -> bool {
    matches!(format.as_deref(), Some("detailed") | Some("full"))
}
fn image_ok(text: String, b64: String, mime: String) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![
        ContentBlock::text(text),
        ContentBlock::image(b64, mime),
    ]))
}
fn guard() -> Result<(), McpError> {
    interrupt::check().map_err(mcp_err)
}

/// Add an image-space `click` point to every match that has a screen `center`.
fn with_click_points(matches: Option<&mut Value>) {
    for m in matches.and_then(Value::as_array_mut).into_iter().flatten() {
        let at = |k: &str| m["center"][k].as_i64().map(|v| v as i32);
        if let (Some(x), Some(y)) = (at("x"), at("y")) {
            let (x, y) = desktop::from_screen(x, y);
            m["click"] = json!({ "x": x, "y": y });
        }
    }
}

/// Drop what schema generators add but no client or model needs.
fn slim_schema(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for noise in ["$schema", "format", "minimum"] {
                m.remove(noise);
            }
            if m.get("title").is_some_and(Value::is_string) {
                m.remove("title");
            }
            if m.get("default").is_some_and(Value::is_null) {
                m.remove("default");
            }
            if let Some(Value::Array(types)) = m.get_mut("type") {
                types.retain(|t| t != "null");
                if types.len() == 1 {
                    let only = types.remove(0);
                    m.insert("type".into(), only);
                }
            }
            m.values_mut().for_each(slim_schema);
        }
        Value::Array(a) => a.iter_mut().for_each(slim_schema),
        _ => {}
    }
}

const READ_ONLY: &[&str] = &[
    "screen_info",
    "take_screenshot",
    "get_cursor_position",
    "get_pixel_color",
    "list_windows",
    "list_apps",
    "get_active_window",
    "get_blocklist",
    "get_system_info",
    "get_clipboard",
    "read_file",
    "list_directory",
    "wait",
    "wait_for",
    "wait_for_screen_change",
    "ocr",
    "find_text",
    "zoom",
    "list_key_names",
    "list_processes",
    "get_ui_tree",
    "find_elements",
    "get_focused_element",
    "get_element_at_point",
    "find_image_on_screen",
];
/// Changes only pointer, focus or window placement.
const HARMLESS: &[&str] = &[
    "observe",
    "move_mouse",
    "scroll",
    "focus_window",
    "window_state",
    "move_resize_window",
    "set_window_topmost",
];

/// Enough for the whole look, act and wait loop.
const CORE: &[&str] = &[
    "list_windows",
    "observe",
    "act",
    "wait_for",
    "find_elements",
    "find_text",
    "take_screenshot",
    "click",
    "drag",
    "scroll",
    "type_text",
    "press_key",
    "launch_app",
];

/// Parse `OPENCONTROL_TOOLS`: names separated by commas, spaces or semicolons, where `core`
/// stands for the short set. `None` keeps every tool.
fn chosen_tools(setting: &str) -> Option<Vec<String>> {
    let names: Vec<String> = setting
        .split([',', ';', ' '])
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .flat_map(|s| match s.as_str() {
            "core" => CORE.iter().map(|t| t.to_string()).collect(),
            _ => vec![s],
        })
        .collect();
    (!names.is_empty() && !names.iter().any(|n| n == "all")).then_some(names)
}

/// The tool list as clients see it: compact schemas plus behaviour hints.
fn tool_list(router: &ToolRouter<Cu>, only: Option<&[String]>) -> Vec<Tool> {
    let mut tools = router.list_all();
    if let Some(only) = only {
        for unknown in only.iter().filter(|n| !tools.iter().any(|t| t.name == **n)) {
            eprintln!("opencontrol: OPENCONTROL_TOOLS names an unknown tool: {unknown}");
        }
        tools.retain(|t| only.iter().any(|n| t.name == *n));
    }
    for t in &mut tools {
        let mut schema = Value::Object((*t.input_schema).clone());
        slim_schema(&mut schema);
        if let Value::Object(m) = schema {
            t.input_schema = Arc::new(m);
        }
        let name = t.name.as_ref();
        t.annotations = if READ_ONLY.contains(&name) {
            Some(ToolAnnotations::new().read_only(true))
        } else if HARMLESS.contains(&name) {
            Some(ToolAnnotations::new().destructive(false))
        } else {
            None
        };
    }
    tools
}

// ---- parameter structs -----------------------------------------------------
// Lenient parameter parsing. MCP hosts/models frequently send numbers as
// strings ("106"), as floats (106.0), or even cram a whole coordinate pair into
// one field ("106, 745"). These helpers coerce those shapes into the expected
// scalar types instead of failing the entire tool call with a -32602 error.
mod flex {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer};
    use serde_json::{Map, Value};

    /// Leading (optionally signed) integer in a string, ignoring junk and any
    /// trailing characters: "106", " 106 ", "106, 745", "x=106.5" -> 106.
    fn parse_first_int(s: &str) -> Option<i64> {
        let b = s.as_bytes();
        let mut i = 0;
        while i < b.len() && b[i] != b'-' && b[i] != b'+' && !b[i].is_ascii_digit() {
            i += 1;
        }
        if i >= b.len() {
            return None;
        }
        let start = i;
        if b[i] == b'-' || b[i] == b'+' {
            i += 1;
        }
        let digits = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == digits {
            return None;
        }
        s[start..i].parse::<i64>().ok()
    }

    /// Every integer in a string: "0, 0, 800, 600" -> [0, 0, 800, 600].
    fn parse_int_list(s: &str) -> Vec<i64> {
        s.split(|c: char| !(c.is_ascii_digit() || c == '-' || c == '+' || c == '.'))
            .filter(|t| !t.is_empty())
            .filter_map(parse_first_int)
            .collect()
    }

    /// Coerce a JSON value (number, float, bool, or numeric string) to i64.
    pub fn value_to_i64(v: &Value) -> Option<i64> {
        match v {
            Value::Number(n) => n
                .as_i64()
                .or_else(|| n.as_u64().map(|u| u as i64))
                .or_else(|| n.as_f64().map(|f| f.round() as i64)),
            Value::String(s) => parse_first_int(s),
            Value::Bool(b) => Some(*b as i64),
            _ => None,
        }
    }

    /// All integers carried by a value (array elements, or numbers in a string).
    fn collect_ints(v: &Value) -> Vec<i64> {
        match v {
            Value::Array(a) => a.iter().filter_map(value_to_i64).collect(),
            Value::String(s) => parse_int_list(s),
            _ => value_to_i64(v).into_iter().collect(),
        }
    }

    /// Deserialize the arguments into a plain JSON object map.
    pub fn object<'de, D>(d: D) -> Result<Map<String, Value>, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Value::deserialize(d)? {
            Value::Object(m) => Ok(m),
            other => Err(D::Error::custom(format!(
                "expected an object, got `{other}`"
            ))),
        }
    }

    /// Resolve an ordered set of coordinate fields, tolerating a single field
    /// that carries them all (e.g. x = "106, 745" or x = [106, 745]).
    pub fn coords<E: Error>(m: &Map<String, Value>, keys: &[&str]) -> Result<Vec<i32>, E> {
        let present: Vec<&Value> = keys
            .iter()
            .filter_map(|k| m.get(*k).filter(|v| !v.is_null()))
            .collect();
        if present.len() == 1 {
            let nums = collect_ints(present[0]);
            if nums.len() >= keys.len() {
                return Ok(nums[..keys.len()].iter().map(|n| *n as i32).collect());
            }
        }
        let mut out = Vec::with_capacity(keys.len());
        for k in keys {
            let v = m
                .get(*k)
                .filter(|v| !v.is_null())
                .ok_or_else(|| E::custom(format!("missing field `{k}`")))?;
            let n = value_to_i64(v)
                .ok_or_else(|| E::custom(format!("field `{k}` must be an integer, got `{v}`")))?;
            out.push(n as i32);
        }
        Ok(out)
    }

    pub fn req_i64<E: Error>(m: &Map<String, Value>, k: &str) -> Result<i64, E> {
        let v = m
            .get(k)
            .filter(|v| !v.is_null())
            .ok_or_else(|| E::custom(format!("missing field `{k}`")))?;
        value_to_i64(v)
            .ok_or_else(|| E::custom(format!("field `{k}` must be an integer, got `{v}`")))
    }

    pub fn req_string<E: Error>(m: &Map<String, Value>, k: &str) -> Result<String, E> {
        m.get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| E::custom(format!("missing string field `{k}`")))
    }

    pub fn opt_string(m: &Map<String, Value>, k: &str) -> Option<String> {
        m.get(k).and_then(|v| v.as_str()).map(|s| s.to_string())
    }
    pub fn opt_i32(m: &Map<String, Value>, k: &str) -> Option<i32> {
        m.get(k).and_then(value_to_i64).map(|n| n as i32)
    }
    pub fn opt_u32(m: &Map<String, Value>, k: &str) -> Option<u32> {
        m.get(k).and_then(value_to_i64).map(|n| n.max(0) as u32)
    }

    // ---- deserialize_with adapters for fields that keep #[derive(Deserialize)].
    pub fn de_i64<'de, D>(d: D) -> Result<i64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(d)?;
        value_to_i64(&v).ok_or_else(|| D::Error::custom(format!("expected an integer, got `{v}`")))
    }
    pub fn de_i64_opt<'de, D>(d: D) -> Result<Option<i64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(d)?;
        if v.is_null() {
            return Ok(None);
        }
        value_to_i64(&v)
            .map(Some)
            .ok_or_else(|| D::Error::custom(format!("expected an integer, got `{v}`")))
    }
    pub fn de_f64<'de, D>(d: D) -> Result<f64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(d)?;
        match &v {
            Value::Number(n) => n.as_f64().ok_or_else(|| D::Error::custom("invalid number")),
            Value::String(s) => s
                .trim()
                .parse::<f64>()
                .map_err(|_| D::Error::custom(format!("expected a number, got `{v}`"))),
            _ => Err(D::Error::custom(format!("expected a number, got `{v}`"))),
        }
    }
    pub fn de_u32_opt<'de, D>(d: D) -> Result<Option<u32>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(d)?;
        if v.is_null() {
            return Ok(None);
        }
        value_to_i64(&v)
            .map(|n| Some(n.max(0) as u32))
            .ok_or_else(|| D::Error::custom(format!("expected an integer, got `{v}`")))
    }
    pub fn de_u64_opt<'de, D>(d: D) -> Result<Option<u64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(d)?;
        if v.is_null() {
            return Ok(None);
        }
        value_to_i64(&v)
            .map(|n| Some(n.max(0) as u64))
            .ok_or_else(|| D::Error::custom(format!("expected an integer, got `{v}`")))
    }
    pub fn de_usize<'de, D>(d: D) -> Result<usize, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(d)?;
        value_to_i64(&v)
            .map(|n| n.max(0) as usize)
            .ok_or_else(|| D::Error::custom(format!("expected a non-negative integer, got `{v}`")))
    }
    pub fn de_usize_opt<'de, D>(d: D) -> Result<Option<usize>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(d)?;
        if v.is_null() {
            return Ok(None);
        }
        value_to_i64(&v)
            .map(|n| Some(n.max(0) as usize))
            .ok_or_else(|| D::Error::custom(format!("expected a non-negative integer, got `{v}`")))
    }
    pub fn de_vec_i32_opt<'de, D>(d: D) -> Result<Option<Vec<i32>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Value::deserialize(d)? {
            Value::Null => Ok(None),
            Value::Array(a) => {
                let mut out = Vec::new();
                for it in &a {
                    if let Some(n) = value_to_i64(it) {
                        out.push(n as i32);
                    } else if let Value::String(s) = it {
                        out.extend(parse_int_list(s).into_iter().map(|n| n as i32));
                    }
                }
                Ok(Some(out))
            }
            Value::String(s) => Ok(Some(
                parse_int_list(&s).into_iter().map(|n| n as i32).collect(),
            )),
            other => value_to_i64(&other)
                .map(|n| Some(vec![n as i32]))
                .ok_or_else(|| D::Error::custom(format!("expected an array, got `{other}`"))),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ScreenshotParams {
    #[schemars(description = "Monitor index (1-based). Omit for the primary monitor.")]
    #[serde(default, deserialize_with = "flex::de_u32_opt")]
    monitor: Option<u32>,
    #[schemars(description = "Absolute desktop region [x, y, width, height]. Overrides monitor.")]
    #[serde(default, deserialize_with = "flex::de_vec_i32_opt")]
    region: Option<Vec<i32>>,
    #[schemars(description = "Capture the whole virtual desktop (all monitors).")]
    full_virtual: Option<bool>,
    #[schemars(description = "Overlay a coordinate grid labelled in image pixels.")]
    grid: Option<bool>,
    #[schemars(description = "Draw the mouse cursor position.")]
    show_cursor: Option<bool>,
    #[schemars(
        description = "Longest image edge in px. Default fits common vision models; 0 = native."
    )]
    #[serde(default, deserialize_with = "flex::de_u32_opt")]
    max_dimension: Option<u32>,
    #[schemars(description = "'jpeg' (default) or 'png'.")]
    image_format: Option<String>,
}

#[derive(Debug, JsonSchema)]
struct PointParams {
    x: i32,
    y: i32,
}
impl<'de> Deserialize<'de> for PointParams {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let m = flex::object(d)?;
        let c = flex::coords::<D::Error>(&m, &["x", "y"])?;
        Ok(Self { x: c[0], y: c[1] })
    }
}

#[derive(Debug, JsonSchema)]
struct ClickParams {
    x: i32,
    y: i32,
    #[schemars(description = "left|right|middle (default left).")]
    button: Option<String>,
    #[schemars(description = "Number of clicks (1=single, 2=double, 3=triple).")]
    clicks: Option<u32>,
}
impl<'de> Deserialize<'de> for ClickParams {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let m = flex::object(d)?;
        let c = flex::coords::<D::Error>(&m, &["x", "y"])?;
        Ok(Self {
            x: c[0],
            y: c[1],
            button: flex::opt_string(&m, "button"),
            clicks: flex::opt_u32(&m, "clicks"),
        })
    }
}

#[derive(Debug, JsonSchema)]
struct DragParams {
    start_x: i32,
    start_y: i32,
    end_x: i32,
    end_y: i32,
    button: Option<String>,
}
impl<'de> Deserialize<'de> for DragParams {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let m = flex::object(d)?;
        let c = flex::coords::<D::Error>(&m, &["start_x", "start_y", "end_x", "end_y"])?;
        Ok(Self {
            start_x: c[0],
            start_y: c[1],
            end_x: c[2],
            end_y: c[3],
            button: flex::opt_string(&m, "button"),
        })
    }
}

#[derive(Debug, JsonSchema)]
struct ScrollParams {
    #[schemars(description = "Image-space point to scroll over.")]
    x: i32,
    y: i32,
    #[schemars(description = "Horizontal notches (negative=left).")]
    scroll_x: Option<i32>,
    #[schemars(description = "Vertical notches (negative=up, positive=down).")]
    scroll_y: Option<i32>,
}
impl<'de> Deserialize<'de> for ScrollParams {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let m = flex::object(d)?;
        let c = flex::coords::<D::Error>(&m, &["x", "y"])?;
        Ok(Self {
            x: c[0],
            y: c[1],
            scroll_x: flex::opt_i32(&m, "scroll_x"),
            scroll_y: flex::opt_i32(&m, "scroll_y"),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TypeTextParams {
    text: String,
    #[schemars(description = "Per-character delay in ms for apps that drop fast input.")]
    #[serde(default, deserialize_with = "flex::de_u64_opt")]
    per_key_delay_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PressKeyParams {
    #[schemars(
        description = "'+'-separated chord using keysym names, e.g. 'Control_L+a', 'Return', 'Tab', 'KP_0'."
    )]
    keys: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct HandleParams {
    #[serde(deserialize_with = "flex::de_i64")]
    window_handle: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WindowStateParams {
    #[serde(deserialize_with = "flex::de_i64")]
    window_handle: i64,
    #[schemars(description = "minimize | maximize | restore.")]
    state: String,
}

#[derive(Debug, JsonSchema)]
struct MoveResizeParams {
    window_handle: i64,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}
impl<'de> Deserialize<'de> for MoveResizeParams {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let m = flex::object(d)?;
        let window_handle = flex::req_i64::<D::Error>(&m, "window_handle")?;
        let c = flex::coords::<D::Error>(&m, &["x", "y", "width", "height"])?;
        Ok(Self {
            window_handle,
            x: c[0],
            y: c[1],
            width: c[2],
            height: c[3],
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LaunchParams {
    #[schemars(
        description = "Executable path or shell identifier (e.g. 'notepad', 'calc.exe', 'ms-settings:')."
    )]
    app: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PowershellParams {
    script: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SetClipboardParams {
    text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadFileParams {
    path: String,
    #[serde(default, deserialize_with = "flex::de_usize_opt")]
    max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WriteFileParams {
    path: String,
    content: String,
    overwrite: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PathParams {
    path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitParams {
    #[serde(deserialize_with = "flex::de_f64")]
    seconds: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ObserveParams {
    #[schemars(
        description = "Window handle from list_windows. Omit to use the foreground window."
    )]
    #[serde(default, deserialize_with = "flex::de_i64_opt")]
    window_handle: Option<i64>,
    #[schemars(description = "Include the accessibility tree (default true).")]
    include_text: Option<bool>,
    #[schemars(description = "Draw numbered Set-of-Marks on the screenshot (default true).")]
    marks: Option<bool>,
    #[schemars(
        description = "'concise' (default) or 'detailed' (adds automation ids and containers)."
    )]
    response_format: Option<String>,
    #[schemars(description = "Return only what differs from your last look at this window.")]
    changes_only: Option<bool>,
    #[schemars(description = "Include the screenshot (default true).")]
    image: Option<bool>,
    #[schemars(description = "Bring the window to the front first (default true).")]
    activate: Option<bool>,
    #[schemars(
        description = "Also list controls that are scrolled out of view (slow on long lists)."
    )]
    include_offscreen: Option<bool>,
    #[schemars(description = "Max controls listed (default 400).")]
    #[serde(default, deserialize_with = "flex::de_usize_opt")]
    max_elements: Option<usize>,
    #[schemars(
        description = "Longest image edge in px. Default fits common vision models; 0 = native."
    )]
    #[serde(default, deserialize_with = "flex::de_u32_opt")]
    max_dimension: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ElementClickParams {
    #[schemars(description = "Element index from observe, act, get_ui_tree or find_elements.")]
    #[serde(deserialize_with = "flex::de_usize")]
    element_index: usize,
    button: Option<String>,
    #[schemars(description = "Double-click when true.")]
    double: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SetValueParams {
    #[serde(deserialize_with = "flex::de_usize")]
    element_index: usize,
    value: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct InvokeParams {
    #[serde(deserialize_with = "flex::de_usize")]
    element_index: usize,
    #[schemars(
        description = "auto|invoke|toggle|expand|collapse|select|scroll up|scroll down|scroll into view|realize|range N|..."
    )]
    action: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OcrParams {
    #[schemars(
        description = "Absolute region [x, y, width, height]. Omit for the whole virtual desktop."
    )]
    #[serde(default, deserialize_with = "flex::de_vec_i32_opt")]
    region: Option<Vec<i32>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FindTextParams {
    #[schemars(description = "Word or phrase to find (case-insensitive).")]
    text: String,
    #[serde(default, deserialize_with = "flex::de_vec_i32_opt")]
    region: Option<Vec<i32>>,
}

#[derive(Debug, JsonSchema)]
struct ZoomParams {
    #[schemars(description = "Image-space region to magnify: x, y, width, height.")]
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}
impl<'de> Deserialize<'de> for ZoomParams {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let m = flex::object(d)?;
        let c = flex::coords::<D::Error>(&m, &["x", "y", "width", "height"])?;
        Ok(Self {
            x: c[0],
            y: c[1],
            width: c[2],
            height: c[3],
        })
    }
}

#[derive(Debug, JsonSchema)]
struct MouseButtonParams {
    #[schemars(description = "down|up.")]
    action: String,
    #[schemars(description = "left|right|middle (default left).")]
    button: Option<String>,
    #[schemars(description = "Optional image-space point to move to first.")]
    x: Option<i32>,
    y: Option<i32>,
}
impl<'de> Deserialize<'de> for MouseButtonParams {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let m = flex::object(d)?;
        let action = flex::req_string::<D::Error>(&m, "action")?;
        let button = flex::opt_string(&m, "button");
        let has_x = m.get("x").is_some_and(|v| !v.is_null());
        let has_y = m.get("y").is_some_and(|v| !v.is_null());
        let (x, y) = if has_x || has_y {
            let c = flex::coords::<D::Error>(&m, &["x", "y"])?;
            (Some(c[0]), Some(c[1]))
        } else {
            (None, None)
        };
        Ok(Self {
            action,
            button,
            x,
            y,
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct KeySequenceParams {
    #[schemars(
        description = "List of '+'-separated chords, pressed in order (e.g. ['alt+f','s'])."
    )]
    chords: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct HoldKeyParams {
    #[schemars(description = "Keys to hold simultaneously (keysym names).")]
    keys: Vec<String>,
    #[schemars(description = "How long to hold, seconds (max 30).")]
    #[serde(deserialize_with = "flex::de_f64")]
    seconds: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TopmostParams {
    #[serde(deserialize_with = "flex::de_i64")]
    window_handle: i64,
    #[schemars(description = "true to pin above all windows, false to unpin.")]
    enabled: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RunCommandParams {
    #[schemars(description = "Executable to run.")]
    program: String,
    #[schemars(description = "Arguments.")]
    args: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListProcessesParams {
    #[schemars(description = "Optional case-insensitive name substring filter.")]
    filter: Option<String>,
    #[schemars(description = "Max processes to return (default 100).")]
    #[serde(default, deserialize_with = "flex::de_usize_opt")]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct KillProcessParams {
    #[schemars(description = "Process id to kill.")]
    #[serde(default, deserialize_with = "flex::de_u32_opt")]
    pid: Option<u32>,
    #[schemars(description = "Or exe name to kill (all matching).")]
    name: Option<String>,
    force: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UiTreeParams {
    #[schemars(description = "Window handle to dump. Omit for the whole desktop.")]
    #[serde(default, deserialize_with = "flex::de_i64_opt")]
    window_handle: Option<i64>,
    #[schemars(
        description = "'concise' (default) or 'detailed' (adds automation ids and containers)."
    )]
    response_format: Option<String>,
    #[schemars(description = "Return only what differs from your last look at this window.")]
    changes_only: Option<bool>,
    #[schemars(
        description = "Also list controls that are scrolled out of view (slow on long lists)."
    )]
    include_offscreen: Option<bool>,
    #[schemars(description = "Max controls listed (default 400).")]
    #[serde(default, deserialize_with = "flex::de_usize_opt")]
    max_elements: Option<usize>,
}

/// Accept a list of steps, a single step, or either one sent as a JSON string.
fn de_steps<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<StepParams>, D::Error> {
    use serde::de::Error;
    let mut v = Value::deserialize(d)?;
    if let Value::String(s) = &v {
        v = serde_json::from_str(s).map_err(D::Error::custom)?;
    }
    if v.is_object() {
        v = Value::Array(vec![v]);
    }
    serde_json::from_value(v).map_err(D::Error::custom)
}

#[derive(Debug, Default, JsonSchema)]
#[schemars(inline)]
struct StepParams {
    #[schemars(
        description = "click|double_click|right_click|set_value|type|key|invoke|toggle|select|expand|collapse|scroll|wait_for|wait"
    )]
    r#do: String,
    #[schemars(description = "Control [index].")]
    index: Option<usize>,
    #[schemars(description = "Or the control's name; waits until it appears.")]
    name: Option<String>,
    #[schemars(description = "Narrows name, e.g. Button.")]
    control_type: Option<String>,
    #[schemars(description = "Or an image-space point.")]
    x: Option<i32>,
    y: Option<i32>,
    #[schemars(description = "For set_value, type; for wait_for: text of any control.")]
    text: Option<String>,
    #[schemars(description = "For key, e.g. 'ctrl+s'.")]
    keys: Option<String>,
    #[schemars(description = "Notches, positive = down.")]
    scroll_y: Option<i32>,
    scroll_x: Option<i32>,
    #[schemars(description = "For wait_for: window title.")]
    window_title: Option<String>,
    #[schemars(description = "For wait_for: until it is gone.")]
    gone: Option<bool>,
    #[schemars(
        description = "For wait; or the longest wait for the control (3) or condition (10)."
    )]
    seconds: Option<f64>,
}
impl<'de> Deserialize<'de> for StepParams {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let m = flex::object(d)?;
        let point = ["x", "y"]
            .iter()
            .any(|k| m.get(*k).is_some_and(|v| !v.is_null()));
        let at = if point {
            Some(flex::coords::<D::Error>(&m, &["x", "y"])?)
        } else {
            None
        };
        let any = |keys: &[&str]| keys.iter().find_map(|k| flex::opt_string(&m, k));
        let number = |k: &str| {
            m.get(k)
                .and_then(|v| v.as_f64().or_else(|| v.as_str()?.trim().parse().ok()))
        };
        let index = ["index", "element_index"]
            .iter()
            .find_map(|k| m.get(*k).and_then(flex::value_to_i64));
        Ok(Self {
            r#do: any(&["do", "action"]).ok_or_else(|| D::Error::custom("missing field `do`"))?,
            index: index.map(|i| i.max(0) as usize),
            name: any(&["name"]),
            control_type: any(&["control_type"]),
            x: at.as_ref().map(|c| c[0]),
            y: at.as_ref().map(|c| c[1]),
            text: any(&["text", "value"]),
            keys: any(&["keys", "key"]),
            scroll_y: flex::opt_i32(&m, "scroll_y"),
            scroll_x: flex::opt_i32(&m, "scroll_x"),
            window_title: any(&["window_title"]),
            gone: m.get("gone").and_then(Value::as_bool),
            seconds: number("seconds").or_else(|| number("timeout")),
        })
    }
}

fn lower(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty())
}

impl StepParams {
    fn into_step(self) -> Result<Step, String> {
        let kind = self
            .r#do
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-'], "_");
        let need =
            |v: Option<String>, what: &str| v.ok_or_else(|| format!("{kind} needs `{what}`"));
        let click = |button: &str, clicks| Do::Click {
            button: button.into(),
            clicks,
        };
        let mut patience = 3.0;
        let act = match kind.as_str() {
            "click" | "left_click" => click("left", 1),
            "double_click" => click("left", 2),
            "right_click" => click("right", 1),
            "middle_click" => click("middle", 1),
            "set_value" | "set" | "fill" => Do::SetValue(need(self.text.clone(), "text")?),
            "type" | "type_text" => Do::Type(need(self.text.clone(), "text")?),
            "key" | "press" | "press_key" | "hotkey" => {
                Do::Keys(need(self.keys.clone().or(self.text.clone()), "keys")?)
            }
            "invoke" | "toggle" | "select" | "expand" | "collapse" => Do::Invoke(kind.clone()),
            "scroll" => Do::Scroll {
                dx: self.scroll_x.unwrap_or(0),
                dy: self.scroll_y.unwrap_or(0),
            },
            "wait" => Do::Wait(self.seconds.unwrap_or(1.0)),
            "wait_for" => {
                patience = 10.0;
                Do::WaitFor(Condition {
                    text: lower(self.text.clone().or(self.name.clone())),
                    control_type: lower(self.control_type.clone()),
                    window_title: lower(self.window_title.clone()),
                    gone: self.gone.unwrap_or(false),
                    ocr: false,
                })
            }
            _ => return Err(format!("unknown step `{}`", self.r#do)),
        };
        let secs = self.seconds.filter(|s| s.is_finite()).unwrap_or(patience);
        Ok(Step {
            act,
            aim: Aim {
                index: self.index,
                name: self.name,
                control_type: self.control_type,
                at: self.x.zip(self.y),
            },
            timeout: Duration::from_secs_f64(secs.clamp(0.0, 120.0)),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ActParams {
    #[schemars(
        description = "Window to act in. Omit for the window of the first index, or the foreground window."
    )]
    #[serde(default, deserialize_with = "flex::de_i64_opt")]
    window_handle: Option<i64>,
    #[schemars(description = "Run in order; the first failure stops the rest.")]
    #[serde(deserialize_with = "de_steps")]
    steps: Vec<StepParams>,
    #[schemars(description = "Look returned afterwards: 'changes' (default), 'full' or 'none'.")]
    observe: Option<String>,
    #[schemars(description = "Add a screenshot (default false).")]
    image: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitForParams {
    #[schemars(
        description = "Text in the name or value of any visible control (case-insensitive)."
    )]
    text: Option<String>,
    #[schemars(description = "Control type, e.g. Button. Alone or with text.")]
    control_type: Option<String>,
    #[schemars(description = "Or part of a window title, in any app.")]
    window_title: Option<String>,
    #[schemars(description = "Wait until it is gone instead (default false).")]
    gone: Option<bool>,
    #[schemars(description = "Also read the window's pixels, for apps that draw their own text.")]
    ocr: Option<bool>,
    #[schemars(description = "Window to watch. Omit for the foreground window.")]
    #[serde(default, deserialize_with = "flex::de_i64_opt")]
    window_handle: Option<i64>,
    #[schemars(description = "Max seconds (default 10, max 120).")]
    timeout: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FindElementsParams {
    #[serde(deserialize_with = "flex::de_i64")]
    window_handle: i64,
    #[schemars(description = "Name substring to match (case-insensitive).")]
    name: Option<String>,
    #[schemars(description = "Control type substring, e.g. Button, Edit, MenuItem.")]
    control_type: Option<String>,
    #[schemars(description = "Max matches (default 30).")]
    #[serde(default, deserialize_with = "flex::de_usize_opt")]
    max_results: Option<usize>,
    #[schemars(
        description = "Search scrolled-away controls too. Done anyway when nothing visible matches."
    )]
    include_offscreen: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FindImageParams {
    #[schemars(description = "Path to the template image (png/jpg) to locate.")]
    template_path: String,
    #[schemars(
        description = "Absolute search region [x, y, width, height]. Omit for whole desktop (slower)."
    )]
    #[serde(default, deserialize_with = "flex::de_vec_i32_opt")]
    region: Option<Vec<i32>>,
    #[schemars(description = "Match threshold 0..1 (default 0.9).")]
    threshold: Option<f32>,
    #[schemars(description = "Return all matches above threshold (default false = best only).")]
    all_matches: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SaveScreenshotParams {
    #[schemars(description = "Destination .png path.")]
    path: String,
    #[schemars(
        description = "Absolute region [x, y, width, height]. Omit for the whole virtual desktop."
    )]
    #[serde(default, deserialize_with = "flex::de_vec_i32_opt")]
    region: Option<Vec<i32>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PasteParams {
    #[schemars(description = "Optional text to place on the clipboard before pasting.")]
    text: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitChangeParams {
    #[schemars(description = "Max seconds to wait (default 10, max 120).")]
    timeout: Option<f64>,
    #[schemars(description = "Poll interval seconds (default 0.4).")]
    poll_interval: Option<f64>,
    #[schemars(description = "Fraction of the screen that must change to count (default 0.01).")]
    threshold: Option<f64>,
    #[schemars(description = "Optional window handle to watch instead of the primary monitor.")]
    window_handle: Option<i64>,
    #[schemars(description = "screen (default), foreground, or window.")]
    scope: Option<String>,
}

// ---- tools -----------------------------------------------------------------
#[tool_router]
impl Cu {
    fn new() -> Self {
        let blocklist = Arc::new(blocklist::Blocklist::load());
        blocklist::install(blocklist.clone());
        let tool_router = Self::tool_router();
        let only = std::env::var("OPENCONTROL_TOOLS")
            .ok()
            .and_then(|v| chosen_tools(&v));
        Self {
            worker: Worker::new(),
            tools: Arc::new(tool_list(&tool_router, only.as_deref())),
            tool_router: Arc::new(tool_router),
            blocklist,
        }
    }

    /// Run a closure on the automation thread, first refusing if the target
    /// window matches the user blocklist. Used by every window-targeting tool.
    async fn guard_hwnd<R, F>(&self, handle: i64, f: F) -> Result<R, McpError>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        self.job(move || {
            blocklist::allow(winutil::hwnd_from_id(handle))?;
            Ok(f())
        })
        .await
    }

    /// Run a fallible closure on the automation thread.
    async fn job<R, F>(&self, f: F) -> Result<R, McpError>
    where
        R: Send + 'static,
        F: FnOnce() -> Result<R, String> + Send + 'static,
    {
        self.job_for(worker::DEFAULT_LIMIT, f).await
    }

    async fn job_for<R, F>(&self, limit: Duration, f: F) -> Result<R, McpError>
    where
        R: Send + 'static,
        F: FnOnce() -> Result<R, String> + Send + 'static,
    {
        self.worker
            .run_for(limit, f)
            .await
            .and_then(|r| r)
            .map_err(mcp_err)
    }

    /// Capture a region (or the whole desktop) with blocked windows redacted.
    fn capture_redacted(
        region: Option<(i32, i32, i32, i32)>,
        bl: &blocklist::Blocklist,
    ) -> Result<capture::Bitmap, String> {
        let mut bm = match region {
            Some((x, y, w, h)) => desktop::capture_region(x, y, w, h)?,
            None => desktop::capture_virtual()?,
        };
        redact::apply_to_bitmap(&mut bm, bl)?;
        Ok(bm)
    }

    fn region_of(region: &Option<Vec<i32>>) -> Option<(i32, i32, i32, i32)> {
        region.as_ref().and_then(|r| {
            if r.len() == 4 {
                Some((r[0], r[1], r[2], r[3]))
            } else {
                None
            }
        })
    }

    #[tool(description = "List monitor layout and the virtual-desktop bounds.")]
    async fn screen_info(&self) -> Result<CallToolResult, McpError> {
        let v = self
            .worker
            .run(desktop::list_monitors)
            .await
            .map_err(mcp_err)?;
        json_ok(&v)
    }

    #[tool(
        description = "Capture the screen (primary monitor by default) and return it as an image. \
Pixel coords (0,0 = top-left of the returned image) are what you pass to click/move/drag. \
Optionally target a monitor, an absolute region, the whole virtual desktop, a coordinate grid, or the cursor."
    )]
    async fn take_screenshot(
        &self,
        Parameters(p): Parameters<ScreenshotParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let region = Self::region_of(&p.region);
        let monitor = p.monitor.unwrap_or(0) as usize;
        let full_virtual = p.full_virtual.unwrap_or(false);
        let grid = p.grid.unwrap_or(false);
        let show_cursor = p.show_cursor.unwrap_or(false);
        let max_dim = p.max_dimension;
        let fmt = p.image_format.unwrap_or_else(|| "jpeg".into());

        let bl = self.blocklist.clone();
        let out = self
            .worker
            .try_run(move || -> Result<(String, String, String), String> {
                let mut bm = if let Some((x, y, w, h)) = region {
                    desktop::capture_region(x, y, w, h)?
                } else if full_virtual {
                    desktop::capture_virtual()?
                } else {
                    desktop::capture_monitor(monitor)?
                };
                redact::apply_to_bitmap(&mut bm, &bl)?;
                let (mut img, scale) = agent::shrink(&bm, max_dim)?;
                if grid {
                    desktop::annotate_grid(&mut img, 100);
                }
                if show_cursor {
                    let (cx, cy) = desktop::cursor_pos();
                    let ix = ((cx - bm.origin_x) as f64 * scale).round() as i32;
                    let iy = ((cy - bm.origin_y) as f64 * scale).round() as i32;
                    desktop::annotate_cursor(&mut img, ix, iy);
                }
                desktop::set_view(bm.origin_x, bm.origin_y, scale);
                let (b64, mime) = desktop::encode(&img, &fmt, agent::JPEG_QUALITY)?;
                let meta = json!({
                    "image_width": img.width(),
                    "image_height": img.height(),
                    "origin_x": bm.origin_x,
                    "origin_y": bm.origin_y,
                    "scale": scale,
                    "coordinate_space": "image pixels (0,0 top-left); pass straight to click/move/drag"
                })
                .to_string();
                Ok((meta, b64, mime))
            })
            .await
            .map_err(mcp_err)?;
        image_ok(format!("Screenshot captured.\n{}", out.0), out.1, out.2)
    }

    #[tool(description = "Return the current mouse cursor position in physical screen pixels.")]
    async fn get_cursor_position(&self) -> Result<CallToolResult, McpError> {
        let (x, y) = self
            .worker
            .run(desktop::cursor_pos)
            .await
            .map_err(mcp_err)?;
        json_ok(&json!({ "x": x, "y": y }))
    }

    #[tool(
        description = "Read the RGB color of a pixel at image-space (x, y) from the last screenshot."
    )]
    async fn get_pixel_color(
        &self,
        Parameters(p): Parameters<PointParams>,
    ) -> Result<CallToolResult, McpError> {
        let (sx, sy) = desktop::to_screen(p.x, p.y);
        let bl = self.blocklist.clone();
        let v = self
            .job(move || {
                agent::allow_point(sx, sy)?;
                let bm = Self::capture_redacted(Some((sx, sy, 1, 1)), &bl)?;
                let (r, g, b) = (bm.rgba[0], bm.rgba[1], bm.rgba[2]);
                Ok(json!({
                    "x": sx, "y": sy, "rgb": [r, g, b],
                    "hex": format!("#{r:02x}{g:02x}{b:02x}")
                }))
            })
            .await?;
        json_ok(&v)
    }

    #[tool(description = "Move the mouse cursor to image-space (x, y) without clicking.")]
    async fn move_mouse(
        &self,
        Parameters(p): Parameters<PointParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let (sx, sy) = desktop::to_screen(p.x, p.y);
        self.job(move || agent::move_to(sx, sy)).await?;
        text_ok(format!("Moved cursor to image ({},{}).", p.x, p.y))
    }

    #[tool(
        description = "Click at image-space (x, y) of the latest screenshot. button=left|right|middle, clicks=1|2|3."
    )]
    async fn click(
        &self,
        Parameters(p): Parameters<ClickParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let (sx, sy) = desktop::to_screen(p.x, p.y);
        let button = p.button.unwrap_or_else(|| "left".into());
        let clicks = p.clicks.unwrap_or(1).max(1);
        self.job(move || agent::click_at(sx, sy, &button, clicks))
            .await?;
        text_ok(format!("Clicked at image ({},{}).", p.x, p.y))
    }

    #[tool(
        description = "Press at the start point, drag to the end point, release (image-space). For sliders, selections, drag-and-drop."
    )]
    async fn drag(
        &self,
        Parameters(p): Parameters<DragParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let from = desktop::to_screen(p.start_x, p.start_y);
        let to = desktop::to_screen(p.end_x, p.end_y);
        let button = p.button.unwrap_or_else(|| "left".into());
        self.job(move || agent::drag(from, to, &button)).await?;
        text_ok(format!(
            "Dragged from ({},{}) to ({},{}).",
            p.start_x, p.start_y, p.end_x, p.end_y
        ))
    }

    #[tool(
        description = "Scroll the wheel over image-space (x, y). scroll_y negative=up, positive=down; scroll_x for horizontal."
    )]
    async fn scroll(
        &self,
        Parameters(p): Parameters<ScrollParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let (sx, sy) = desktop::to_screen(p.x, p.y);
        let dx = p.scroll_x.unwrap_or(0);
        let dy = p.scroll_y.unwrap_or(0);
        self.job(move || agent::scroll(sx, sy, dx, dy)).await?;
        text_ok(format!("Scrolled ({dx},{dy}) at image ({},{}).", p.x, p.y))
    }

    #[tool(
        description = "Type Unicode text into the focused control. Set per_key_delay_ms for apps that drop fast input."
    )]
    async fn type_text(
        &self,
        Parameters(p): Parameters<TypeTextParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let delay = p.per_key_delay_ms.unwrap_or(0);
        let n = p.text.chars().count();
        let limit = input::type_text_limit(&p.text, delay);
        self.job_for(limit, move || agent::type_text(&p.text, delay))
            .await?;
        text_ok(format!("Typed {n} characters."))
    }

    #[tool(
        description = "Press a '+'-separated key chord using keysym names (e.g. 'Control_L+a', 'Return', 'Alt_L+F4')."
    )]
    async fn press_key(
        &self,
        Parameters(p): Parameters<PressKeyParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let keys = p.keys.clone();
        self.job(move || agent::press(&keys)).await?;
        text_ok(format!("Pressed {}.", p.keys))
    }

    #[tool(
        description = "List targetable top-level windows: handle (id), title and owning app path."
    )]
    async fn list_windows(&self) -> Result<CallToolResult, McpError> {
        let bl = self.blocklist.clone();
        let wins = self
            .worker
            .run(move || {
                let open: Vec<_> = winutil::enum_top_level()
                    .into_iter()
                    .filter(|&h| bl.is_empty() || !bl.is_blocked(&winutil::window_info(h)))
                    .collect();
                mirror::listed(&open);
                open.into_iter().map(winutil::to_window).collect::<Vec<_>>()
            })
            .await
            .map_err(mcp_err)?;
        json_ok(&json!({ "count": wins.len(), "windows": wins }))
    }

    #[tool(
        description = "List installed apps (from Start Menu shortcuts) with running state and any open windows."
    )]
    async fn list_apps(&self) -> Result<CallToolResult, McpError> {
        let bl = self.blocklist.clone();
        let apps = self
            .worker
            .run(move || {
                let mut apps = installed::list_installed_apps();
                if !bl.is_empty() {
                    apps.retain(|a| {
                        let info = blocklist::WindowInfo {
                            exe_path: Some(a.id.clone()),
                            ..Default::default()
                        };
                        !bl.is_blocked(&info)
                    });
                    for a in &mut apps {
                        a.windows.retain(|w| {
                            !bl.is_blocked(&winutil::window_info(winutil::hwnd_from_id(w.id)))
                        });
                    }
                }
                apps
            })
            .await
            .map_err(mcp_err)?;
        json_ok(&json!({ "count": apps.len(), "apps": apps }))
    }

    #[tool(description = "Return the active (foreground) window's handle, title and app.")]
    async fn get_active_window(&self) -> Result<CallToolResult, McpError> {
        let bl = self.blocklist.clone();
        let v = self
            .worker
            .try_run(move || -> Result<Value, String> {
                let hwnd = winutil::foreground_window().ok_or("no foreground window")?;
                if !bl.is_empty() && bl.is_blocked(&winutil::window_info(hwnd)) {
                    return Ok(Value::Null);
                }
                let mut value =
                    serde_json::to_value(winutil::to_window(hwnd)).unwrap_or(Value::Null);
                if let Some((l, t, r, b)) = winutil::visible_frame_rect(hwnd) {
                    value["visible_bounds"] = json!({
                        "x": l,
                        "y": t,
                        "width": r - l,
                        "height": b - t,
                    });
                }
                if let Some(affinity) = winutil::display_affinity(hwnd) {
                    value["display_affinity"] = json!({
                        "value": affinity,
                        "name": winutil::display_affinity_name(affinity),
                        "capture_excluded": affinity == 0x0000_0011,
                    });
                }
                Ok(value)
            })
            .await
            .map_err(mcp_err)?;
        json_ok(&v)
    }

    #[tool(
        description = "Show the user-configured application blocklist (read-only). Lists which apps are redacted from screenshots/OCR and refused for control. The agent cannot change this; it is set by the user."
    )]
    async fn get_blocklist(&self) -> Result<CallToolResult, McpError> {
        let bl = &self.blocklist;
        let rules: Vec<Value> = bl
            .rules
            .iter()
            .map(|r| {
                let mode = match r.mode.unwrap_or(bl.default_mode) {
                    blocklist::RedactMode::Solid(rgb) => json!({
                        "type": "solid",
                        "color": format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]),
                    }),
                    blocklist::RedactMode::Blur(s) => json!({ "type": "blur", "sigma": s }),
                };
                json!({
                    "exe_name": r.exe_name,
                    "exe_path": r.exe_path,
                    "title": r.title,
                    "class_name": r.class_name,
                    "mode": mode,
                })
            })
            .collect();
        json_ok(&json!({
            "active": !bl.is_empty(),
            "fail_closed": bl.fail_closed,
            "rule_count": bl.rules.len(),
            "rules": rules,
            "note": "Read-only. Configured by the user via blocklist.json or OPENCONTROL_BLOCK_* \
                     environment variables; the agent cannot modify it."
        }))
    }

    #[tool(
        description = "Bring a window to the foreground and give it focus. handle from list_windows."
    )]
    async fn focus_window(
        &self,
        Parameters(p): Parameters<HandleParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let handle = p.window_handle;
        let ok = self
            .guard_hwnd(handle, move || {
                let hwnd = winutil::hwnd_from_id(handle);
                mirror::watch(hwnd);
                winutil::activate(hwnd)
            })
            .await?;
        text_ok(format!("focus_window ok={ok}"))
    }

    #[tool(
        description = "Minimize, maximize, or restore a window. state=minimize|maximize|restore."
    )]
    async fn window_state(
        &self,
        Parameters(p): Parameters<WindowStateParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let st = p.state.clone();
        let handle = p.window_handle;
        self.guard_hwnd(handle, move || {
            winutil::window_state(winutil::hwnd_from_id(handle), &st)
        })
        .await?
        .map_err(mcp_err)?;
        text_ok(format!("window {} -> {}", p.window_handle, p.state))
    }

    #[tool(description = "Move and resize a window to an absolute desktop rectangle.")]
    async fn move_resize_window(
        &self,
        Parameters(p): Parameters<MoveResizeParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let handle = p.window_handle;
        self.guard_hwnd(handle, move || {
            winutil::set_window_bounds(winutil::hwnd_from_id(handle), p.x, p.y, p.width, p.height)
        })
        .await?
        .map_err(mcp_err)?;
        text_ok("window moved/resized")
    }

    #[tool(description = "Request a window to close (the app may prompt to save).")]
    async fn close_window(
        &self,
        Parameters(p): Parameters<HandleParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let handle = p.window_handle;
        self.guard_hwnd(handle, move || {
            winutil::close_window(winutil::hwnd_from_id(handle))
        })
        .await?
        .map_err(mcp_err)?;
        text_ok("close requested")
    }

    #[tool(description = "Launch an app by executable path or shell identifier.")]
    async fn launch_app(
        &self,
        Parameters(p): Parameters<LaunchParams>,
    ) -> Result<CallToolResult, McpError> {
        let app = p.app.clone();
        if !self.blocklist.is_empty() {
            let info = blocklist::WindowInfo {
                exe_path: Some(app.clone()),
                ..Default::default()
            };
            if self.blocklist.is_blocked(&info) {
                return Err(blocked_err());
            }
        }
        self.worker
            .try_run(move || winutil::launch_app(&app))
            .await
            .map_err(mcp_err)?;
        text_ok(format!("Launched {}.", p.app))
    }

    #[tool(
        description = "Run a PowerShell script and return stdout/stderr/exit code (output bounded)."
    )]
    async fn run_powershell(
        &self,
        Parameters(p): Parameters<PowershellParams>,
    ) -> Result<CallToolResult, McpError> {
        let v = tokio::task::spawn_blocking(move || sys::run_powershell(&p.script, 120))
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        json_ok(&v)
    }

    #[tool(
        description = "Return host system info: OS, CPU, memory, monitors, virtual screen size."
    )]
    async fn get_system_info(&self) -> Result<CallToolResult, McpError> {
        let v = tokio::task::spawn_blocking(sys::system_info)
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?;
        json_ok(&v)
    }

    #[tool(description = "Read the clipboard text.")]
    async fn get_clipboard(&self) -> Result<CallToolResult, McpError> {
        let s = tokio::task::spawn_blocking(sys::get_clipboard)
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        json_ok(&json!({ "text": s }))
    }

    #[tool(description = "Set the clipboard text.")]
    async fn set_clipboard(
        &self,
        Parameters(p): Parameters<SetClipboardParams>,
    ) -> Result<CallToolResult, McpError> {
        let n = p.text.len();
        tokio::task::spawn_blocking(move || sys::set_clipboard(&p.text))
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        text_ok(format!("Clipboard set ({n} bytes)."))
    }

    #[tool(description = "Read a UTF-8 text file (bounded). Useful for files an app saved.")]
    async fn read_file(
        &self,
        Parameters(p): Parameters<ReadFileParams>,
    ) -> Result<CallToolResult, McpError> {
        let max = p.max_bytes.unwrap_or(200_000);
        let s = tokio::task::spawn_blocking(move || sys::read_file(&p.path, max))
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        text_ok(s)
    }

    #[tool(description = "Write a UTF-8 text file. overwrite=false fails if it exists.")]
    async fn write_file(
        &self,
        Parameters(p): Parameters<WriteFileParams>,
    ) -> Result<CallToolResult, McpError> {
        let overwrite = p.overwrite.unwrap_or(false);
        tokio::task::spawn_blocking(move || sys::write_file(&p.path, &p.content, overwrite))
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        text_ok("file written")
    }

    #[tool(description = "List the entries of a directory.")]
    async fn list_directory(
        &self,
        Parameters(p): Parameters<PathParams>,
    ) -> Result<CallToolResult, McpError> {
        let v = tokio::task::spawn_blocking(move || sys::list_directory(&p.path))
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        json_ok(&v)
    }

    #[tool(
        description = "Pause for a number of seconds (max 60). Prefer wait_for, which ends as soon as the UI is ready."
    )]
    async fn wait(
        &self,
        Parameters(p): Parameters<WaitParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let secs = if p.seconds.is_finite() {
            p.seconds.clamp(0.0, 60.0)
        } else {
            0.0
        };
        let end = std::time::Instant::now() + Duration::from_secs_f64(secs);
        while let Some(left) = end.checked_duration_since(std::time::Instant::now()) {
            tokio::time::sleep(left.min(Duration::from_millis(50))).await;
            guard()?;
        }
        text_ok(format!("Waited {secs:.2}s."))
    }

    #[tool(
        description = "Do several actions in one call, then return what changed once the window has settled. \
Steps address controls by index or by name (names wait until the control appears, so a menu or dialog \
opened by one step can be used by the next). The first failure stops the rest. Example: \
[{\"do\":\"set_value\",\"name\":\"User name\",\"text\":\"ann\"},{\"do\":\"click\",\"name\":\"Save\"},{\"do\":\"wait_for\",\"text\":\"Saved\"}]"
    )]
    async fn act(&self, Parameters(p): Parameters<ActParams>) -> Result<CallToolResult, McpError> {
        guard()?;
        if p.steps.is_empty() || p.steps.len() > 50 {
            return Err(mcp_err("act needs 1 to 50 steps"));
        }
        let steps = p
            .steps
            .into_iter()
            .enumerate()
            .map(|(i, s)| {
                s.into_step()
                    .map_err(|e| format!("step {}: {e}; nothing was done", i + 1))
            })
            .collect::<Result<Vec<Step>, String>>()
            .map_err(mcp_err)?;
        let image = p.image.unwrap_or(false);
        let look = match p.observe.as_deref().unwrap_or("changes") {
            "none" if !image => None,
            mode => Some(Look {
                image,
                activate: false,
                tree: mode != "none",
                changes_only: mode == "changes",
                ..Default::default()
            }),
        };
        let limit = steps.iter().fold(Duration::from_secs(30), |sum, s| {
            sum + s.timeout
                + match &s.act {
                    Do::Type(t) => input::type_text_limit(t, 0),
                    Do::Wait(secs) => Duration::from_secs_f64(secs.clamp(0.0, 60.0)),
                    _ => Duration::from_secs(10),
                }
        });
        let handle = p.window_handle;
        let seen = self
            .job_for(limit, move || agent::act(handle, &steps, look.as_ref()))
            .await?;
        seen_ok(seen)
    }

    #[tool(
        description = "Wait until a control, text or window appears (or is gone), then return at once with its [index]. \
With no condition: until the window stops changing. Returns met=false on timeout."
    )]
    async fn wait_for(
        &self,
        Parameters(p): Parameters<WaitForParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let secs = p.timeout.filter(|t| t.is_finite()).unwrap_or(10.0);
        let timeout = Duration::from_secs_f64(secs.clamp(0.0, 120.0));
        let cond = Condition {
            text: lower(p.text),
            control_type: lower(p.control_type),
            window_title: lower(p.window_title),
            gone: p.gone.unwrap_or(false),
            ocr: p.ocr.unwrap_or(false),
        };
        let handle = p.window_handle;
        let w = self
            .job_for(timeout + Duration::from_secs(30), move || {
                agent::wait_for(&cond, handle, timeout)
            })
            .await?;
        json_ok(&json!({
            "met": w.met,
            "elapsed_seconds": (w.elapsed.as_secs_f64() * 100.0).round() / 100.0,
            "result": w.what,
        }))
    }

    #[tool(
        description = "Primary tool: see a window. Returns a screenshot with numbered boxes plus its visible controls, \
one per line: [index] Type \"name\"=\"value\" states {unusual actions} @x,y. Act on an index with act, \
click_element, set_element_value or invoke_element. Open menus and dialogs are included. Set changes_only=true \
to repeat cheaply. Omit window_handle to use the foreground window."
    )]
    async fn observe(
        &self,
        Parameters(p): Parameters<ObserveParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let d = Look::default();
        let look = Look {
            tree: p.include_text.unwrap_or(true),
            image: p.image.unwrap_or(true),
            marks: p.marks.unwrap_or(true),
            activate: p.activate.unwrap_or(true),
            changes_only: p.changes_only.unwrap_or(false),
            detailed: is_detailed(&p.response_format),
            include_offscreen: p.include_offscreen.unwrap_or(false),
            max_elements: p.max_elements.unwrap_or(d.max_elements),
            max_dimension: p.max_dimension,
        };
        let handle = p.window_handle;
        let seen = self
            .job(move || agent::observe(agent::target(handle)?, &look))
            .await?;
        seen_ok(seen)
    }

    #[tool(
        description = "Click a control by its [index] with the real mouse. Checks first that it still is the same control, \
scrolls it into view, and refuses if it is disabled or gone."
    )]
    async fn click_element(
        &self,
        Parameters(p): Parameters<ElementClickParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let button = p.button.unwrap_or_else(|| "left".into());
        let clicks = if p.double.unwrap_or(false) { 2 } else { 1 };
        text_ok(
            self.job(move || agent::click_element(p.element_index, &button, clicks))
                .await?,
        )
    }

    #[tool(
        description = "Replace the value of an editable control by [index] without mouse, keyboard or focus, and report what it holds afterwards. Faster than typing."
    )]
    async fn set_element_value(
        &self,
        Parameters(p): Parameters<SetValueParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        text_ok(
            self.job(move || uia::set_value(p.element_index, &p.value))
                .await?,
        )
    }

    #[tool(
        description = "Use a control by [index] without the mouse: auto (default: its natural action), invoke, toggle, select, expand, collapse, scroll up|down|left|right, scroll into view, range N."
    )]
    async fn invoke_element(
        &self,
        Parameters(p): Parameters<InvokeParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let action = p.action.unwrap_or_else(|| "auto".into());
        text_ok(
            self.job(move || agent::invoke_element(p.element_index, &action))
                .await?,
        )
    }

    #[tool(
        description = "Read on-screen text with built-in Windows OCR. Returns the text plus per-word boxes in absolute screen pixels. Give a region when you can. To click text, use find_text."
    )]
    async fn ocr(&self, Parameters(p): Parameters<OcrParams>) -> Result<CallToolResult, McpError> {
        guard()?;
        let region = Self::region_of(&p.region);
        let bl = self.blocklist.clone();
        let v = self
            .job(move || ocr::recognize_bitmap(Self::capture_redacted(region, &bl)?))
            .await?;
        json_ok(&v)
    }

    #[tool(
        description = "Find a word or phrase on screen via OCR. Each match has 'click' (pass to click) and 'center' (absolute screen pixels)."
    )]
    async fn find_text(
        &self,
        Parameters(p): Parameters<FindTextParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let region = Self::region_of(&p.region);
        let needle = p.text.to_lowercase();
        let bl = self.blocklist.clone();
        let mut v = self
            .job(move || {
                let words = ocr::recognize_bitmap(Self::capture_redacted(region, &bl)?)?;
                Ok(json!({ "query": needle, "matches": ocr::find_phrase(&words, &needle) }))
            })
            .await?;
        with_click_points(v.get_mut("matches"));
        json_ok(&v)
    }

    #[tool(
        description = "Magnify an image-space region (x, y, width, height from the last screenshot) and return it at native resolution so small text/icons are legible. Does not change what you control."
    )]
    async fn zoom(
        &self,
        Parameters(p): Parameters<ZoomParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let (sx1, sy1) = desktop::to_screen(p.x, p.y);
        let (sx2, sy2) = desktop::to_screen(p.x + p.width, p.y + p.height);
        let (w, h) = ((sx2 - sx1).max(1), (sy2 - sy1).max(1));
        let bl = self.blocklist.clone();
        let out = self
            .worker
            .try_run(move || -> Result<(String, String, String), String> {
                let mut bm = desktop::capture_region(sx1, sy1, w, h)?;
                redact::apply_to_bitmap(&mut bm, &bl)?;
                let img = desktop::bitmap_to_image(&bm).ok_or("failed to wrap pixels")?;
                let (b64, mime) = desktop::encode(&img, "png", 100)?;
                let meta = json!({ "image_width": img.width(), "image_height": img.height(),
                    "note": "magnified view only; coordinate space unchanged" })
                .to_string();
                Ok((meta, b64, mime))
            })
            .await
            .map_err(mcp_err)?;
        image_ok(format!("Zoomed region.\n{}", out.0), out.1, out.2)
    }

    #[tool(description = "Double-click at image-space (x, y).")]
    async fn double_click(
        &self,
        Parameters(p): Parameters<PointParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let (sx, sy) = desktop::to_screen(p.x, p.y);
        self.job(move || agent::click_at(sx, sy, "left", 2)).await?;
        text_ok(format!("Double-clicked at image ({},{}).", p.x, p.y))
    }

    #[tool(description = "Right-click at image-space (x, y) to open a context menu.")]
    async fn right_click(
        &self,
        Parameters(p): Parameters<PointParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let (sx, sy) = desktop::to_screen(p.x, p.y);
        self.job(move || agent::click_at(sx, sy, "right", 1))
            .await?;
        text_ok(format!("Right-clicked at image ({},{}).", p.x, p.y))
    }

    #[tool(
        description = "Press or release a mouse button on its own: action=down|up, optionally moving to image-space (x, y) first."
    )]
    async fn mouse_button(
        &self,
        Parameters(p): Parameters<MouseButtonParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let button = p.button.unwrap_or_else(|| "left".into());
        let done = format!("Mouse {} {button}.", p.action);
        let at = p.x.zip(p.y).map(|(x, y)| desktop::to_screen(x, y));
        self.job(move || agent::mouse_button(&p.action, &button, at))
            .await?;
        text_ok(done)
    }

    #[tool(description = "Alias of press_key.")]
    async fn hotkey(
        &self,
        Parameters(p): Parameters<PressKeyParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let keys = p.keys.clone();
        self.job(move || agent::press(&keys)).await?;
        text_ok(format!("Pressed {}.", p.keys))
    }

    #[tool(
        description = "Press key chords in order (e.g. ['alt+f','s'] for the File menu, then S)."
    )]
    async fn key_combo_sequence(
        &self,
        Parameters(p): Parameters<KeySequenceParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let n = p.chords.len();
        self.job(move || p.chords.iter().try_for_each(|c| agent::press(c)))
            .await?;
        text_ok(format!("Pressed {n} chord(s)."))
    }

    #[tool(description = "Hold a set of keys down for a number of seconds (max 30), then release.")]
    async fn hold_key(
        &self,
        Parameters(p): Parameters<HoldKeyParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let secs = p.seconds;
        let n = p.keys.len();
        self.job(move || agent::hold(&p.keys, secs)).await?;
        text_ok(format!("Held {n} key(s) for {secs:.2}s."))
    }

    #[tool(
        description = "List the accepted key names for press_key / hotkey / hold_key (keysym-style)."
    )]
    async fn list_key_names(&self) -> Result<CallToolResult, McpError> {
        json_ok(&json!({ "keys": opencontrol::keysym::all_names() }))
    }

    #[tool(description = "Pin a window above all others (enabled=true) or unpin it (false).")]
    async fn set_window_topmost(
        &self,
        Parameters(p): Parameters<TopmostParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let enabled = p.enabled;
        let handle = p.window_handle;
        self.guard_hwnd(handle, move || {
            winutil::set_topmost(winutil::hwnd_from_id(handle), enabled)
        })
        .await?
        .map_err(mcp_err)?;
        text_ok(format!("window {} topmost={}", p.window_handle, p.enabled))
    }

    #[tool(
        description = "Run an executable with arguments and return stdout/stderr/exit code (output bounded)."
    )]
    async fn run_command(
        &self,
        Parameters(p): Parameters<RunCommandParams>,
    ) -> Result<CallToolResult, McpError> {
        let args = p.args.unwrap_or_default();
        let v = tokio::task::spawn_blocking(move || sys::run_command(&p.program, &args, 120))
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        json_ok(&v)
    }

    #[tool(
        description = "List running processes (pid + exe name), optionally filtered by a name substring."
    )]
    async fn list_processes(
        &self,
        Parameters(p): Parameters<ListProcessesParams>,
    ) -> Result<CallToolResult, McpError> {
        let filter = p.filter.clone();
        let limit = p.limit.unwrap_or(100);
        let v = tokio::task::spawn_blocking(move || sys::list_processes(filter.as_deref(), limit))
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        json_ok(&v)
    }

    #[tool(
        description = "Terminate a process by pid, or by exe name (all matching). Destructive; use deliberately."
    )]
    async fn kill_process(
        &self,
        Parameters(p): Parameters<KillProcessParams>,
    ) -> Result<CallToolResult, McpError> {
        let name = p.name.clone();
        let pid = p.pid;
        let force = p.force.unwrap_or(false);
        let v = tokio::task::spawn_blocking(move || sys::kill_process(pid, name.as_deref(), force))
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        json_ok(&v)
    }

    #[tool(
        description = "The control list of observe without a screenshot and without bringing the window forward: the cheapest look. Omit window_handle for the whole desktop."
    )]
    async fn get_ui_tree(
        &self,
        Parameters(p): Parameters<UiTreeParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        // The whole-desktop tree would expose blocked windows; require a specific
        // window (still checked below) whenever a blocklist is active.
        if p.window_handle.is_none() && !self.blocklist.is_empty() {
            return Err(mcp_err(
                "a blocklist is active: pass window_handle to get_ui_tree (desktop-wide trees are \
                 disabled to avoid exposing blocked apps)",
            ));
        }
        let look = Look {
            image: false,
            activate: false,
            changes_only: p.changes_only.unwrap_or(false),
            detailed: is_detailed(&p.response_format),
            include_offscreen: p.include_offscreen.unwrap_or(false),
            max_elements: p.max_elements.unwrap_or(agent::MAX_ELEMENTS),
            ..Default::default()
        };
        let handle = p.window_handle;
        let text = self
            .job(move || match handle {
                Some(_) => agent::observe(agent::target(handle)?, &look).map(|s| s.text),
                None => agent::desktop_tree(&look),
            })
            .await?;
        text_ok(text)
    }

    #[tool(
        description = "Find controls in a window by name and/or control_type substring, best match first. Returns each [index], its bounds and 'click' point."
    )]
    async fn find_elements(
        &self,
        Parameters(p): Parameters<FindElementsParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let q = uia::Query::new(p.name.as_deref(), p.control_type.as_deref());
        let max = p.max_results.unwrap_or(30);
        let everywhere = p.include_offscreen.unwrap_or(false);
        let mut v = self
            .job(move || {
                uia::find_elements(agent::target(Some(p.window_handle))?, &q, max, everywhere)
            })
            .await?;
        with_click_points(v.get_mut("elements"));
        json_ok(&v)
    }

    #[tool(
        description = "Return the control that currently has keyboard focus (role, name, automation id, center)."
    )]
    async fn get_focused_element(&self) -> Result<CallToolResult, McpError> {
        let v = self
            .job(|| {
                winutil::foreground_window().map_or(Ok(()), blocklist::allow)?;
                uia::focused_element()
            })
            .await?;
        json_ok(&v)
    }

    #[tool(
        description = "Identify the UI element under an image-space point (x, y) from the last screenshot."
    )]
    async fn get_element_at_point(
        &self,
        Parameters(p): Parameters<PointParams>,
    ) -> Result<CallToolResult, McpError> {
        let (sx, sy) = desktop::to_screen(p.x, p.y);
        let v = self
            .job(move || {
                agent::allow_point(sx, sy)?;
                uia::element_at_point(sx, sy)
            })
            .await?;
        json_ok(&v)
    }

    #[tool(
        description = "Locate a template image on screen. Each match has 'click' (pass to click) and 'center' (absolute screen pixels). A region makes it faster."
    )]
    async fn find_image_on_screen(
        &self,
        Parameters(p): Parameters<FindImageParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let region = Self::region_of(&p.region);
        let threshold = p.threshold.unwrap_or(0.9);
        let all = p.all_matches.unwrap_or(false);
        let bl = self.blocklist.clone();
        let mut v = self
            .job(move || {
                let bm = Self::capture_redacted(region, &bl)?;
                vision::find_image(&bm, &p.template_path, threshold, all)
            })
            .await?;
        with_click_points(v.get_mut("matches"));
        json_ok(&v)
    }

    #[tool(
        description = "Capture the screen (or an absolute region) and save it to a .png file on disk."
    )]
    async fn save_screenshot(
        &self,
        Parameters(p): Parameters<SaveScreenshotParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        let region = Self::region_of(&p.region);
        let path = p.path.clone();
        let bl = self.blocklist.clone();
        self.worker
            .try_run(move || -> Result<(), String> {
                let mut bm = match region {
                    Some((x, y, w, h)) => desktop::capture_region(x, y, w, h)?,
                    None => desktop::capture_virtual()?,
                };
                redact::apply_to_bitmap(&mut bm, &bl)?;
                desktop::save_png(&bm, &path)
            })
            .await
            .map_err(mcp_err)?;
        text_ok(format!("Saved screenshot to {}.", p.path))
    }

    #[tool(
        description = "Paste with Ctrl+V into the focused control, optionally putting text on the clipboard first."
    )]
    async fn paste(
        &self,
        Parameters(p): Parameters<PasteParams>,
    ) -> Result<CallToolResult, McpError> {
        guard()?;
        if let Some(text) = p.text.clone() {
            tokio::task::spawn_blocking(move || sys::set_clipboard(&text))
                .await
                .map_err(|e| mcp_err(format!("join error: {e}")))?
                .map_err(mcp_err)?;
        }
        self.worker
            .try_run(|| agent::press("ctrl+v"))
            .await
            .map_err(mcp_err)?;
        text_ok("Pasted via Ctrl+V.")
    }

    #[tool(
        description = "Copy the current selection (Ctrl+C) and return the resulting clipboard text."
    )]
    async fn copy_selection(&self) -> Result<CallToolResult, McpError> {
        guard()?;
        self.worker
            .try_run(|| agent::press("ctrl+c"))
            .await
            .map_err(mcp_err)?;
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let text = tokio::task::spawn_blocking(sys::get_clipboard)
            .await
            .map_err(|e| mcp_err(format!("join error: {e}")))?
            .map_err(mcp_err)?;
        json_ok(&json!({ "text": text }))
    }

    #[tool(
        description = "Block until the screen changes from now, or until timeout. Useful after triggering an action whose completion time is unknown (e.g. a page load)."
    )]
    async fn wait_for_screen_change(
        &self,
        Parameters(p): Parameters<WaitChangeParams>,
    ) -> Result<CallToolResult, McpError> {
        let timeout = p.timeout.unwrap_or(10.0).clamp(0.5, 120.0);
        let poll = p.poll_interval.unwrap_or(0.4).max(0.1);
        let threshold = p.threshold.unwrap_or(0.01);
        let scope = p
            .scope
            .unwrap_or_else(|| "screen".to_string())
            .to_ascii_lowercase();
        let handle = p.window_handle;
        let bl = self.blocklist.clone();
        let target = self
            .worker
            .try_run(move || -> Result<Option<i64>, String> {
                let hwnd = match (handle, scope.as_str()) {
                    (Some(h), _) => Some(winutil::hwnd_from_id(h)),
                    (None, "foreground" | "window") => winutil::foreground_window(),
                    _ => None,
                };
                if let Some(hwnd) = hwnd {
                    if !winutil::is_window(hwnd) {
                        return Err("target window is not open".into());
                    }
                    if !bl.is_empty() && bl.is_blocked(&winutil::window_info(hwnd)) {
                        return Err(
                            "target application is blocked by the user's OpenControl blocklist"
                                .into(),
                        );
                    }
                    Ok(Some(winutil::id_from_hwnd(hwnd)))
                } else {
                    Ok(None)
                }
            })
            .await
            .map_err(mcp_err)?;

        let baseline = self
            .worker
            .try_run(move || {
                if let Some(h) = target {
                    capture::capture_window(winutil::hwnd_from_id(h))
                        .map(|bm| desktop::signature(&bm))
                } else {
                    desktop::capture_monitor(0).map(|bm| desktop::signature(&bm))
                }
            })
            .await
            .map_err(mcp_err)?;
        let start = std::time::Instant::now();
        let mut changed = false;
        while start.elapsed().as_secs_f64() < timeout {
            tokio::time::sleep(std::time::Duration::from_secs_f64(poll)).await;
            let cur = self
                .worker
                .try_run(move || {
                    if let Some(h) = target {
                        capture::capture_window(winutil::hwnd_from_id(h))
                            .map(|bm| desktop::signature(&bm))
                    } else {
                        desktop::capture_monitor(0).map(|bm| desktop::signature(&bm))
                    }
                })
                .await
                .map_err(mcp_err)?;
            if desktop::signature_diff(&baseline, &cur) >= threshold {
                changed = true;
                break;
            }
        }
        json_ok(&json!({
            "changed": changed,
            "elapsed_seconds": (start.elapsed().as_secs_f64() * 100.0).round() / 100.0,
            "scope": if target.is_some() { "window" } else { "screen" }
        }))
    }
}

impl ServerHandler for Cu {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        // The newest revision offered; older clients get the one they ask for.
        info.protocol_version = ProtocolVersion::LATEST;
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.server_info = Implementation::from_build_env();
        info.instructions = Some(INSTRUCTIONS.into());
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        // The list is fixed for the life of the process.
        Ok(ListToolsResult::with_all_items(self.tools.to_vec()).with_ttl_ms(3_600_000))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|t| t.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        capture::wgc::warm_up();
        if self.get_tool(&request.name).is_none() {
            return Err(McpError::invalid_params("tool not found", None));
        }
        let cancelled = context.ct.clone();
        // Dropping the call makes the automation thread give up on it.
        tokio::select! {
            r = self.tool_router.call(ToolCallContext::new(self, request, context)) => r,
            _ = cancelled.cancelled() => Err(mcp_err("cancelled by the client")),
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    set_console_title("OpenControl");
    interrupt::spawn_escape_watcher();
    let cu = Cu::new();
    let rule_count = cu.blocklist.rules.len();
    if rule_count > 0 {
        eprintln!(
            "opencontrol: {rule_count} blocklist rule(s) active \
             (matching apps are redacted from captures and refused for control)"
        );
    }
    let service = cu.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

/// Set the console window title (no-op if not attached to a console).
fn set_console_title(title: &str) {
    use windows::Win32::System::Console::SetConsoleTitleW;
    use windows::core::HSTRING;
    let _ = unsafe { SetConsoleTitleW(&HSTRING::from(title)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse<T: for<'de> Deserialize<'de>>(v: Value) -> T {
        serde_json::from_value(v).expect("deserialize")
    }

    #[test]
    fn tool_choice_expands_core_and_keeps_all_by_default() {
        assert_eq!(chosen_tools(" "), None);
        assert_eq!(chosen_tools("core, all"), None);
        assert_eq!(chosen_tools("OCR;click").unwrap(), ["ocr", "click"]);
        let core = chosen_tools("core,zoom").unwrap();
        let listed = tool_list(&Cu::tool_router(), Some(&core));
        assert_eq!(listed.len(), CORE.len() + 1);
    }

    #[test]
    fn point_accepts_plain_integers() {
        let p: PointParams = parse(json!({ "x": 106, "y": 745 }));
        assert_eq!((p.x, p.y), (106, 745));
    }

    #[test]
    fn point_accepts_numeric_strings() {
        let p: PointParams = parse(json!({ "x": "106", "y": "745" }));
        assert_eq!((p.x, p.y), (106, 745));
    }

    #[test]
    fn point_accepts_floats() {
        let p: PointParams = parse(json!({ "x": 106.4, "y": 745.9 }));
        assert_eq!((p.x, p.y), (106, 746));
    }

    #[test]
    fn point_splits_combined_coordinate_string() {
        // The exact failure from the field report: "106, 745" in one field.
        let p: PointParams = parse(json!({ "x": "106, 745" }));
        assert_eq!((p.x, p.y), (106, 745));
    }

    #[test]
    fn point_splits_combined_array() {
        let p: PointParams = parse(json!({ "x": [106, 745] }));
        assert_eq!((p.x, p.y), (106, 745));
    }

    #[test]
    fn click_splits_combined_and_coerces_clicks() {
        let p: ClickParams = parse(json!({ "x": "100, 200", "button": "right", "clicks": "2" }));
        assert_eq!((p.x, p.y), (100, 200));
        assert_eq!(p.button.as_deref(), Some("right"));
        assert_eq!(p.clicks, Some(2));
    }

    #[test]
    fn drag_splits_four_packed_coordinates() {
        let p: DragParams = parse(json!({ "start_x": "1, 2, 3, 4" }));
        assert_eq!((p.start_x, p.start_y, p.end_x, p.end_y), (1, 2, 3, 4));
    }

    #[test]
    fn drag_accepts_separate_fields() {
        let p: DragParams = parse(json!({ "start_x": 1, "start_y": 2, "end_x": 3, "end_y": 4 }));
        assert_eq!((p.start_x, p.start_y, p.end_x, p.end_y), (1, 2, 3, 4));
    }

    #[test]
    fn zoom_splits_packed_region() {
        let p: ZoomParams = parse(json!({ "x": "10, 20, 30, 40" }));
        assert_eq!((p.x, p.y, p.width, p.height), (10, 20, 30, 40));
    }

    #[test]
    fn scroll_negative_and_string_notches() {
        let p: ScrollParams = parse(json!({ "x": 5, "y": 6, "scroll_y": "-3" }));
        assert_eq!((p.x, p.y), (5, 6));
        assert_eq!(p.scroll_y, Some(-3));
    }

    #[test]
    fn move_resize_handle_and_packed_rect() {
        let p: MoveResizeParams = parse(json!({ "window_handle": "12345", "x": "0, 0, 800, 600" }));
        assert_eq!(p.window_handle, 12345);
        assert_eq!((p.x, p.y, p.width, p.height), (0, 0, 800, 600));
    }

    #[test]
    fn mouse_button_optional_point_split() {
        let p: MouseButtonParams = parse(json!({ "action": "down", "x": "30, 40" }));
        assert_eq!(p.action, "down");
        assert_eq!((p.x, p.y), (Some(30), Some(40)));

        let none: MouseButtonParams = parse(json!({ "action": "up" }));
        assert_eq!((none.x, none.y), (None, None));
    }

    #[test]
    fn screenshot_region_from_string_and_handle_coercion() {
        let p: ScreenshotParams = parse(json!({ "region": "0, 0, 800, 600", "monitor": "2" }));
        assert_eq!(p.region, Some(vec![0, 0, 800, 600]));
        assert_eq!(p.monitor, Some(2));
    }

    #[test]
    fn screenshot_region_from_mixed_array() {
        let p: ScreenshotParams = parse(json!({ "region": ["0", 0, "800", 600] }));
        assert_eq!(p.region, Some(vec![0, 0, 800, 600]));
    }

    #[test]
    fn element_index_from_string() {
        let p: ElementClickParams = parse(json!({ "element_index": "7" }));
        assert_eq!(p.element_index, 7);
    }

    #[test]
    fn handle_from_string() {
        let p: HandleParams = parse(json!({ "window_handle": "98765" }));
        assert_eq!(p.window_handle, 98765);
    }

    #[test]
    fn wait_seconds_from_string() {
        let p: WaitParams = parse(json!({ "seconds": "1.5" }));
        assert!((p.seconds - 1.5).abs() < 1e-9);
    }
}
