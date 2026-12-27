use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, POINT, RECT, TRUE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, CREATE_NEW_CONSOLE, CreateProcessW, GetCurrentProcess, GetCurrentThreadId,
    OpenProcess, OpenProcessToken, PROCESS_INFORMATION, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, STARTUPINFOW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GA_ROOTOWNER, GW_HWNDPREV, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
    GetClassNameW, GetForegroundWindow, GetWindow, GetWindowDisplayAffinity, GetWindowLongW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HWND_NOTOPMOST,
    HWND_TOP, HWND_TOPMOST, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, IsZoomed, MSG,
    PM_NOREMOVE, PeekMessageW, PostMessageW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow,
    SetWindowPos, ShowWindowAsync, WM_CLOSE, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP, WindowFromPoint,
};
use windows::core::BOOL;
use windows::core::{PCWSTR, PWSTR};

/// How long to wait for another application to carry out a window request.
const SETTLE: Duration = Duration::from_millis(300);

use crate::protocol::Window;

pub fn hwnd_from_id(id: i64) -> HWND {
    HWND(id as *mut c_void)
}
pub fn id_from_hwnd(hwnd: HWND) -> i64 {
    hwnd.0 as i64
}

pub fn is_window(hwnd: HWND) -> bool {
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

pub fn foreground_window() -> Option<HWND> {
    let h = unsafe { GetForegroundWindow() };
    if h.0.is_null() { None } else { Some(h) }
}

extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        if IsWindowVisible(hwnd).as_bool() {
            (*(lparam.0 as *mut Vec<HWND>)).push(hwnd);
        }
    }
    TRUE
}

/// Every visible top-level window, topmost first, including untitled and tool windows.
pub fn enum_visible() -> Vec<HWND> {
    let mut acc: Vec<HWND> = Vec::new();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::EnumWindows(
            Some(enum_proc),
            LPARAM(&mut acc as *mut _ as isize),
        );
    }
    acc
}

/// True for a titled window that is not a tool window: one a user would call an open window.
pub fn is_user_window(hwnd: HWND) -> bool {
    unsafe {
        GetWindowTextLengthW(hwnd) != 0
            && GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0
    }
}

/// True for an overlay that lets clicks, and usually the picture, through.
pub fn is_click_through(hwnd: HWND) -> bool {
    unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0 }
}

pub fn enum_top_level() -> Vec<HWND> {
    let mut all = enum_visible();
    all.retain(|h| is_user_window(*h));
    all
}

pub fn window_title(hwnd: HWND) -> Option<String> {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return None;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let n = GetWindowTextW(hwnd, &mut buf);
        if n <= 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

pub fn window_class(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut buf);
        if n <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

/// True if the window is cloaked by DWM (hidden on another virtual desktop, a
/// suspended UWP app, minimized-to-tray, etc.). Cloaked windows are still
/// enumerated but are not actually visible, so they must not count as occluders
/// nor as on-screen blocked windows during redaction.
pub fn is_cloaked(hwnd: HWND) -> bool {
    unsafe {
        let mut cloaked: u32 = 0;
        let res = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        );
        res.is_ok() && cloaked != 0
    }
}

/// Gather the facts needed to evaluate the user blocklist against a window.
pub fn window_info(hwnd: HWND) -> crate::blocklist::WindowInfo {
    let pid = window_pid(hwnd);
    crate::blocklist::WindowInfo {
        pid,
        exe_path: process_path(pid),
        title: window_title(hwnd),
        class_name: window_class(hwnd),
        rect: window_rect(hwnd),
    }
}

/// The window at the end of the owner chain; the window itself when nothing owns it.
pub fn root_owner(hwnd: HWND) -> HWND {
    let owner = unsafe { GetAncestor(hwnd, GA_ROOTOWNER) };
    if owner.0.is_null() { hwnd } else { owner }
}

/// The top-level (root) window under a physical screen point, if any.
pub fn window_at_point(x: i32, y: i32) -> Option<HWND> {
    unsafe {
        let h = WindowFromPoint(POINT { x, y });
        if h.0.is_null() {
            return None;
        }
        let root = GetAncestor(h, GA_ROOT);
        Some(if root.0.is_null() { h } else { root })
    }
}

/// Find visible transient companion windows (menus, dropdowns, popups, tooltips)
/// associated with the target, ordered bottom-to-top by z-order so callers can
/// assign increasing zIndex. These often hold the UI an agent must act on
/// (open menus, combo lists) but are separate top-level windows.
pub fn transient_popups(target: HWND) -> Vec<HWND> {
    let target_pid = window_pid(target);
    // Walk z-order from the target upward (GW_HWNDPREV = window above).
    let mut above: Vec<HWND> = Vec::new();
    unsafe {
        let mut cur = target;
        loop {
            let prev = GetWindow(cur, GW_HWNDPREV);
            match prev {
                Ok(p) if !p.0.is_null() => {
                    if !IsWindow(Some(p)).as_bool() {
                        break;
                    }
                    above.push(p);
                    cur = p;
                    if above.len() > 200 {
                        break; // safety bound
                    }
                }
                _ => break,
            }
        }
    }
    // above[0] is just above target, last is topmost. Keep that order so the
    // caller assigns zIndex 1,2,3 with topmost largest.
    let mut out: Vec<HWND> = Vec::new();
    for hwnd in above {
        if !is_transient_companion(hwnd, target, target_pid) {
            continue;
        }
        out.push(hwnd);
        if out.len() >= 6 {
            break; // cap layered captures
        }
    }
    out
}

fn is_transient_companion(hwnd: HWND, target: HWND, target_pid: u32) -> bool {
    if hwnd == target {
        return false;
    }
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
    }
    // Must have a non-empty rectangle.
    let rect = match window_rect(hwnd) {
        Some(r) => r,
        None => return false,
    };
    let (l, t, r, b) = rect;
    if (r - l) < 2 || (b - t) < 2 {
        return false;
    }
    let class = window_class(hwnd);
    // Classic transient classes: menus (#32768), tooltips, combo dropdowns.
    let transient_class = matches!(
        class.as_str(),
        "#32768" | "tooltips_class32" | "ComboLBox" | "DropDown" | "Auto-Suggest Dropdown"
    );
    if transient_class {
        return true;
    }
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        // Child windows are captured with their parent, not separately.
        if style & WS_CHILD.0 != 0 {
            return false;
        }
        let is_popup = style & WS_POPUP.0 != 0;
        // Owned by the target window?
        let owner = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
        let owned_by_target = owner == target;
        // Same process popup (e.g. a Qt/Electron popup that owns its own HWND).
        let same_pid_popup = is_popup && window_pid(hwnd) == target_pid;
        owned_by_target || same_pid_popup
    }
}

pub fn process_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        // The second size is the longest path Windows supports.
        let path = [260usize, 32_768].into_iter().find_map(|len| {
            let mut buf = vec![0u16; len];
            let mut size = len as u32;
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
            .ok()?;
            Some(String::from_utf16_lossy(&buf[..size as usize]))
        });
        let _ = CloseHandle(handle);
        path
    }
}

pub fn window_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        if r.right <= r.left || r.bottom <= r.top {
            return None;
        }
        Some((r.left, r.top, r.right, r.bottom))
    }
}

pub fn visible_frame_rect(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    unsafe {
        let mut r = RECT::default();
        let res = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        );
        if res.is_err() || r.right <= r.left || r.bottom <= r.top {
            return None;
        }
        Some((r.left, r.top, r.right, r.bottom))
    }
}

pub fn capture_origin_for_size(hwnd: HWND, width: i32, height: i32) -> (i32, i32) {
    let visible = visible_frame_rect(hwnd);
    if let Some((l, t, r, b)) = visible
        && (r - l - width).abs() <= 2
        && (b - t - height).abs() <= 2
    {
        return (l, t);
    }
    window_rect(hwnd)
        .map(|(l, t, _, _)| (l, t))
        .unwrap_or((0, 0))
}

pub fn display_affinity(hwnd: HWND) -> Option<u32> {
    unsafe {
        let mut affinity = 0u32;
        GetWindowDisplayAffinity(hwnd, &mut affinity).ok()?;
        Some(affinity)
    }
}

pub fn display_affinity_name(value: u32) -> &'static str {
    match value {
        0x0000_0000 => "none",
        0x0000_0001 => "monitor",
        0x0000_0011 => "exclude_from_capture",
        _ => "unknown",
    }
}

pub fn to_window(hwnd: HWND) -> Window {
    let app = process_path(window_pid(hwnd)).unwrap_or_else(|| "unknown".to_string());
    Window {
        app,
        id: id_from_hwnd(hwnd),
        title: window_title(hwnd),
    }
}

pub fn list_windows() -> Vec<Window> {
    enum_top_level().into_iter().map(to_window).collect()
}

/// True if Windows considers the window's thread unresponsive (no message handling
/// for about 5 seconds).
pub fn is_hung(hwnd: HWND) -> bool {
    unsafe { IsHungAppWindow(hwnd).as_bool() }
}

/// Integrity level of a process (`None` = ourselves). Medium is 0x2000, high (run as
/// administrator) 0x3000.
fn integrity_level(pid: Option<u32>) -> windows::core::Result<u32> {
    struct Owned(HANDLE);
    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    unsafe {
        let process = Owned(match pid {
            Some(pid) => OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?,
            None => GetCurrentProcess(),
        });
        let mut token = HANDLE::default();
        OpenProcessToken(process.0, TOKEN_QUERY, &mut token)?;
        let token = Owned(token);
        // u64 elements give the buffer the alignment of the structure read from it.
        let mut buf = [0u64; 16];
        let mut len = 0u32;
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr() as *mut c_void),
            std::mem::size_of_val(&buf) as u32,
            &mut len,
        )?;
        let sid = (*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid) as u32;
        Ok(*GetSidSubAuthority(sid, count.saturating_sub(1)))
    }
}

/// `theirs` is `None` when Windows refused to tell. It refuses for processes above us,
/// so without administrator rights that counts as elevated.
fn is_above(theirs: Option<u32>, ours: u32) -> bool {
    const HIGH: u32 = 0x3000;
    match theirs {
        Some(theirs) => theirs > ours,
        None => ours < HIGH,
    }
}

/// True if a process runs at a higher integrity level than OpenControl. Windows then
/// silently drops our input to its windows (UIPI). `SendInput` does not report this,
/// so callers need this check to tell the user.
pub fn is_elevated_above_us(pid: u32) -> bool {
    let Ok(ours) = integrity_level(None) else {
        return false;
    };
    match integrity_level(Some(pid)) {
        Ok(theirs) => is_above(Some(theirs), ours),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => is_above(None, ours),
        Err(_) => false, // no such process
    }
}

/// Poll `done` until it holds or the settle time is over.
fn settled(done: impl Fn() -> bool) -> bool {
    let begun = Instant::now();
    loop {
        if done() {
            return true;
        }
        if begun.elapsed() >= SETTLE {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// True if the window, or a modal dialog that blocks it, is in the foreground.
fn is_foreground(hwnd: HWND) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        fg == hwnd
            || (!fg.0.is_null()
                && !IsWindowEnabled(hwnd).as_bool()
                && GetAncestor(fg, GA_ROOTOWNER) == hwnd)
    }
}

/// Shares input state with another thread until dropped.
struct AttachedInput {
    ours: u32,
    theirs: u32,
}

impl AttachedInput {
    fn new(theirs: u32) -> Option<Self> {
        unsafe {
            let ours = GetCurrentThreadId();
            if theirs == 0 || theirs == ours {
                return None;
            }
            // Attaching fails for a thread without a message queue; peeking creates it.
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
            AttachThreadInput(ours, theirs, true)
                .as_bool()
                .then_some(AttachedInput { ours, theirs })
        }
    }
}

impl Drop for AttachedInput {
    fn drop(&mut self) {
        unsafe {
            let _ = AttachThreadInput(self.ours, self.theirs, false);
        }
    }
}

/// Bring a window to the foreground. True only if it verifiably got there.
///
/// Uses only requests that do not wait for the target, so a hung application cannot
/// block the caller.
pub fn activate(hwnd: HWND) -> bool {
    if !is_window(hwnd) {
        return false;
    }
    unsafe {
        let minimized = IsIconic(hwnd).as_bool();
        if !minimized && is_foreground(hwnd) {
            return true;
        }
        if minimized {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        } else if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_SHOW);
        }
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
        let accepted = SetForegroundWindow(hwnd).as_bool();
        let there = || is_foreground(hwnd) && !IsIconic(hwnd).as_bool();
        if accepted && settled(there) {
            return true;
        }
        // Foreground lock: Windows accepts the request from the process that sent the
        // last input. This works where sharing input state below does not, e.g. Firefox.
        if crate::input::claim_last_input().is_ok()
            && SetForegroundWindow(hwnd).as_bool()
            && settled(there)
        {
            return true;
        }
        // Windows also accepts it from a thread that shares its
        // input state with the current foreground thread. Sharing it with a hung
        // thread would make us hang too.
        let fg = GetForegroundWindow();
        if !fg.0.is_null()
            && !is_hung(fg)
            && !is_hung(hwnd)
            && let Some(_attached) = AttachedInput::new(GetWindowThreadProcessId(fg, None))
        {
            let _ = SetForegroundWindow(hwnd);
        }
        settled(there)
    }
}

/// Start a program without handing it our standard streams: those carry the MCP
/// protocol, and std's `Command` would pass them on.
fn spawn_detached(program: &str) -> windows::core::Result<()> {
    let mut command: Vec<u16> = format!("\"{}\"", program.trim_matches('"'))
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NEW_CONSOLE,
            None,
            PCWSTR::null(),
            &startup,
            &mut process,
        )?;
        let _ = CloseHandle(process.hThread);
        let _ = CloseHandle(process.hProcess);
    }
    Ok(())
}

pub fn launch_app(app: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let app = app.trim();
    if app.is_empty() {
        return Err("empty app identifier".into());
    }
    // Direct spawn for a concrete executable / path.
    let looks_like_path =
        app.contains('\\') || app.contains('/') || app.to_ascii_lowercase().ends_with(".exe");
    if looks_like_path {
        return spawn_detached(app).map_err(|e| format!("spawn failed: {e}"));
    }
    // Otherwise use the shell so aliases / URIs (calc, notepad, ms-settings:) resolve.
    Command::new("cmd")
        .args(["/c", "start", "", app])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("shell start failed: {e}"))
}

fn require_window(hwnd: HWND) -> Result<(), String> {
    if is_window(hwnd) {
        Ok(())
    } else {
        Err("window is not open".into())
    }
}

fn require_responsive(hwnd: HWND) -> Result<(), String> {
    if is_hung(hwnd) {
        Err("the window is not responding; the change takes effect if it recovers".into())
    } else {
        Ok(())
    }
}

/// Set window state: "minimize" | "maximize" | "restore".
pub fn window_state(hwnd: HWND, state: &str) -> Result<(), String> {
    let cmd = match state.trim().to_ascii_lowercase().as_str() {
        "minimize" | "min" => SW_MINIMIZE,
        "maximize" | "max" => SW_MAXIMIZE,
        "restore" | "normal" => SW_RESTORE,
        other => return Err(format!("unknown window state: {other}")),
    };
    require_window(hwnd)?;
    unsafe {
        let _ = ShowWindowAsync(hwnd, cmd);
        require_responsive(hwnd)?;
        let was_minimized = IsIconic(hwnd).as_bool();
        settled(|| match cmd {
            SW_MINIMIZE => IsIconic(hwnd).as_bool(),
            SW_MAXIMIZE => IsZoomed(hwnd).as_bool(),
            // Restoring a minimized window may bring it back maximized.
            _ => !IsIconic(hwnd).as_bool() && (was_minimized || !IsZoomed(hwnd).as_bool()),
        });
    }
    Ok(())
}

/// Request a window to close (posts WM_CLOSE; the app may prompt to save).
pub fn close_window(hwnd: HWND) -> Result<(), String> {
    unsafe {
        PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))
            .map_err(|e| format!("close failed: {e}"))
    }
}

/// Pin a window above (or unpin from) all others.
pub fn set_topmost(hwnd: HWND, enabled: bool) -> Result<(), String> {
    let target = if enabled {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    unsafe {
        SetWindowPos(
            hwnd,
            Some(target),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
        .map_err(|e| format!("set_topmost failed: {e}"))?;
        require_responsive(hwnd)?;
        settled(|| {
            let topmost = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
            topmost == enabled
        });
    }
    Ok(())
}

/// Move/resize a window to absolute virtual-desktop pixels (restores if min/maxed).
pub fn set_window_bounds(
    hwnd: HWND,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<(), String> {
    require_window(hwnd)?;
    unsafe {
        let arranged = || IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool();
        if arranged() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            require_responsive(hwnd)?;
            // A window minimized from the maximized state needs a second restore.
            if !settled(|| !IsIconic(hwnd).as_bool()) || arranged() {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                settled(|| !arranged());
            }
        }
        let before = window_rect(hwnd);
        SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
        .map_err(|e| format!("move failed: {e}"))?;
        require_responsive(hwnd)?;
        // Applications may enforce their own size limits, so any change counts.
        let wanted = Some((x, y, x.saturating_add(width), y.saturating_add(height)));
        if before != wanted {
            settled(|| window_rect(hwnd) != before);
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub fn unused_void(_p: *mut c_void) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use windows::Win32::System::StationsAndDesktops::{
        GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::w;

    /// Window tests only run on the hidden desktop of tests/isolated.py.
    fn on_hidden_desktop() -> bool {
        let mut buf = [0u16; 128];
        unsafe {
            let desktop = GetThreadDesktop(GetCurrentThreadId()).unwrap();
            let _ = GetUserObjectInformationW(
                HANDLE(desktop.0),
                UOI_NAME,
                Some(buf.as_mut_ptr() as *mut c_void),
                std::mem::size_of_val(&buf) as u32,
                None,
            );
        }
        let hidden = String::from_utf16_lossy(&buf).starts_with("oc-test");
        if !hidden {
            eprintln!("skipped: run through tests/isolated.py");
        }
        hidden
    }

    #[test]
    fn hung_window_never_blocks_us() {
        if !on_hidden_desktop() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (stop, stopped) = mpsc::channel::<()>();
        // The window's thread never handles messages.
        let owner = std::thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("OC hung window"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                50,
                50,
                300,
                200,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            tx.send(id_from_hwnd(hwnd)).unwrap();
            let _ = stopped.recv();
        });
        let hwnd = hwnd_from_id(rx.recv().unwrap());
        std::thread::sleep(Duration::from_millis(5500));

        let begun = Instant::now();
        let outcome = (
            activate(hwnd),
            window_state(hwnd, "minimize"),
            set_topmost(hwnd, true),
            set_window_bounds(hwnd, 10, 10, 400, 300),
        );
        let took = begun.elapsed();
        println!(
            "hung={} activate/state/top/bounds {outcome:?} in {took:?}",
            is_hung(hwnd)
        );
        assert!(took < Duration::from_secs(3), "{took:?}");
        drop(stop);
        owner.join().unwrap();
        assert!(!activate(hwnd), "a closed window cannot be activated");
        assert!(window_state(hwnd, "restore").is_err());
    }

    #[test]
    fn integrity_comparison() {
        assert!(is_above(Some(0x3000), 0x2000));
        assert!(!is_above(Some(0x2000), 0x2000));
        assert!(!is_above(Some(0x1000), 0x2000));
        assert!(is_above(None, 0x2000));
        assert!(!is_above(None, 0x3000));
    }

    #[test]
    fn our_own_process_is_not_above_us() {
        let level = integrity_level(None).unwrap();
        assert!((0x1000..=0x4000).contains(&level), "{level:#x}");
        assert!(!is_elevated_above_us(std::process::id()));
        // Not a multiple of four, so it can never be a process id.
        assert!(!is_elevated_above_us(3));
        println!(
            "own level {level:#x}, System above us: {}",
            is_elevated_above_us(4)
        );
    }

    #[test]
    fn process_path_finds_this_test() {
        let exe = std::env::current_exe().unwrap();
        let found = process_path(std::process::id()).unwrap();
        assert!(found.eq_ignore_ascii_case(&exe.to_string_lossy()));
        assert_eq!(process_path(0), None);
    }

    #[test]
    fn invalid_requests_fail_cleanly() {
        let none = hwnd_from_id(0);
        assert!(!activate(none));
        assert!(!is_hung(none));
        assert!(window_state(none, "sideways").is_err());
        assert!(window_state(none, "minimize").is_err());
        assert!(set_window_bounds(none, 0, 0, 1, 1).is_err());
        assert!(launch_app("  ").is_err());
        assert!(launch_app(r"C:\no\such\program-oc.exe").is_err());
    }
}
