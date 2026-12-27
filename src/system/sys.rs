use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};

pub fn system_info() -> Value {
    use windows::Win32::System::SystemInformation::{
        GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CMONITORS, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    };

    let mut si = SYSTEM_INFO::default();
    unsafe { GetSystemInfo(&mut si) };

    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let (total_mb, avail_mb) = unsafe {
        if GlobalMemoryStatusEx(&mut mem).is_ok() {
            (
                (mem.ullTotalPhys / 1024 / 1024) as i64,
                (mem.ullAvailPhys / 1024 / 1024) as i64,
            )
        } else {
            (0, 0)
        }
    };

    let (vw, vh, monitors) = unsafe {
        (
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
            GetSystemMetrics(SM_CMONITORS),
        )
    };

    json!({
        "os": "Windows",
        "arch": std::env::consts::ARCH,
        "cpu_logical": si.dwNumberOfProcessors,
        "memory_total_mb": total_mb,
        "memory_available_mb": avail_mb,
        "monitors": monitors,
        "virtual_screen": { "width": vw, "height": vh },
        "hostname": hostname(),
    })
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into())
}

// ---------------------------------------------------------------------------
// Clipboard (text)
// ---------------------------------------------------------------------------
pub fn get_clipboard() -> Result<String, String> {
    use clipboard_win::{formats, get_clipboard};
    get_clipboard(formats::Unicode).map_err(|e| format!("clipboard read failed: {e}"))
}

pub fn set_clipboard(text: &str) -> Result<(), String> {
    use clipboard_win::{formats, set_clipboard};
    set_clipboard(formats::Unicode, text).map_err(|e| format!("clipboard write failed: {e}"))
}

// ---------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------
/// Run a PowerShell script and capture stdout/stderr/exit code (bounded output).
pub fn run_powershell(script: &str, timeout_secs: u64) -> Result<Value, String> {
    run_capture(
        "powershell.exe",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ],
        timeout_secs,
    )
}

/// Run an arbitrary command with args and capture output.
pub fn run_command(program: &str, args: &[String], timeout_secs: u64) -> Result<Value, String> {
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_capture(program, &refs, timeout_secs)
}

/// Most output kept per stream, half from the start and half from the end.
const OUTPUT_CAP: usize = 60_000;
/// How long to wait for the pipes to close once the process has ended. A process it
/// left in the background may keep them open forever.
const PIPE_GRACE: Duration = Duration::from_millis(1000);
/// Most bytes `read_file` returns, whatever the caller asks for.
const READ_CAP: usize = 16 * 1024 * 1024;

/// Keeps the first and last bytes of a stream of any length.
struct HeadTail {
    half: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted: u64,
}

impl HeadTail {
    fn new(cap: usize) -> Self {
        HeadTail {
            half: cap / 2,
            head: Vec::new(),
            tail: VecDeque::new(),
            omitted: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        let (first, rest) = data.split_at(data.len().min(self.half - self.head.len()));
        self.head.extend_from_slice(first);
        self.tail.extend(rest);
        let excess = self.tail.len().saturating_sub(self.half);
        self.tail.drain(..excess);
        self.omitted += excess as u64;
    }

    fn text(&self) -> String {
        let mut tail: Vec<u8> = self.tail.iter().copied().collect();
        if self.omitted == 0 {
            let mut all = self.head.clone();
            all.append(&mut tail);
            return decode_console(&all);
        }
        let head = &self.head[..utf8_floor(&self.head)];
        // Skip the rest of a character that began in the omitted part.
        let start = tail
            .iter()
            .take(3)
            .take_while(|&&b| b & 0xC0 == 0x80)
            .count();
        format!(
            "{}\n...[truncated: {} bytes omitted]...\n{}",
            decode_console(head),
            self.omitted,
            decode_console(&tail[start..])
        )
    }
}

/// Length of `data` without an incomplete UTF-8 sequence at its end.
fn utf8_floor(data: &[u8]) -> usize {
    match std::str::from_utf8(data) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        Err(_) => {
            // Invalid earlier on; still look at the last character only.
            let tail = data.len().saturating_sub(3);
            (tail..data.len())
                .rev()
                .find(|&i| data[i] >= 0xC0)
                .filter(|&i| {
                    let need = match data[i] {
                        0xF0.. => 4,
                        0xE0.. => 3,
                        _ => 2,
                    };
                    data.len() - i < need
                })
                .unwrap_or(data.len())
        }
        Ok(_) => data.len(),
    }
}

/// Console programs write UTF-8, UTF-16 with a byte order mark, or, by default, the
/// OEM code page.
fn decode_console(data: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(data) {
        return text.strip_prefix('\u{feff}').unwrap_or(text).to_string();
    }
    if let Some(rest) = data.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    // Mostly valid multi-byte UTF-8 is UTF-8 with a few bad bytes.
    let lossy = String::from_utf8_lossy(data);
    let bad = lossy.matches('\u{fffd}').count();
    let good = lossy.chars().filter(|c| !c.is_ascii()).count() - bad;
    if good > bad {
        return lossy.into_owned();
    }
    decode_oem(data).unwrap_or_else(|| lossy.into_owned())
}

fn decode_oem(data: &[u8]) -> Option<String> {
    use windows::Win32::Globalization::{
        GetOEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar,
    };
    unsafe {
        let page = GetOEMCP();
        let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
        let len = MultiByteToWideChar(page, flags, data, None);
        if len <= 0 {
            return None;
        }
        let mut wide = vec![0u16; len as usize];
        let n = MultiByteToWideChar(page, flags, data, Some(&mut wide));
        (n > 0).then(|| String::from_utf16_lossy(&wide[..n as usize]))
    }
}

/// Output of one pipe, filled by its own thread so that neither stream can block the
/// child while we wait for the other.
struct Capture {
    state: Mutex<(HeadTail, bool)>,
    closed: Condvar,
}

impl Capture {
    fn lock(&self) -> MutexGuard<'_, (HeadTail, bool)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn start(mut pipe: impl Read + Send + 'static) -> Result<Arc<Self>, String> {
        let capture = Arc::new(Capture {
            state: Mutex::new((HeadTail::new(OUTPUT_CAP), false)),
            closed: Condvar::new(),
        });
        let sink = capture.clone();
        std::thread::Builder::new()
            .name("cu-pipe".into())
            .spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                // Keeps draining even after the caller has its answer: closing the pipe
                // could break a program that was started in the background.
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => sink.lock().0.push(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                sink.lock().1 = true;
                sink.closed.notify_all();
            })
            .map_err(|e| format!("could not read the output: {e}"))?;
        Ok(capture)
    }

    /// The text so far, whether it was cut, and whether the pipe is still open.
    fn finish(&self, deadline: Instant) -> (String, bool, bool) {
        let left = deadline.saturating_duration_since(Instant::now());
        let (state, _) = self
            .closed
            .wait_timeout_while(self.lock(), left, |s| !s.1)
            .unwrap_or_else(|e| e.into_inner());
        (state.0.text(), state.0.omitted > 0, !state.1)
    }
}

/// A job object holding a command and everything it starts. Dropping it kills them
/// all unless [`Tree::release`] was called.
struct Tree(HANDLE);

impl Tree {
    fn new() -> windows::core::Result<Self> {
        use windows::Win32::System::JobObjects::CreateJobObjectW;
        let tree = Tree(unsafe { CreateJobObjectW(None, windows::core::PCWSTR::null())? });
        tree.set_kill_on_close(true)?;
        Ok(tree)
    }

    fn set_kill_on_close(&self, kill: bool) -> windows::core::Result<()> {
        use windows::Win32::System::JobObjects::{
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // Without this, programs that start a child outside their job fail to do so.
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        if kill {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        unsafe {
            SetInformationJobObject(
                self.0,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                std::mem::size_of_val(&limits) as u32,
            )
        }
    }

    /// Let programs the command left running live on.
    fn release(self) {
        if let Err(e) = self.set_kill_on_close(false) {
            eprintln!("opencontrol: keeping a job handle open: {e}");
            std::mem::forget(self);
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[link(name = "ntdll")]
unsafe extern "system" {
    /// Not in the official headers, but exported unchanged since Windows XP. The
    /// documented way needs the main thread, which std keeps to itself; finding it
    /// takes a snapshot of every thread in the system, about 50 ms per command.
    fn NtResumeProcess(process: HANDLE) -> i32;
}

/// Put a suspended child into a new job, then let it run.
fn contain(child: &Child) -> Result<Tree, String> {
    use windows::Win32::System::JobObjects::AssignProcessToJobObject;
    let tree = Tree::new().map_err(|e| format!("could not create a job object: {e}"))?;
    unsafe { AssignProcessToJobObject(tree.0, HANDLE(child.as_raw_handle())) }
        .map_err(|e| format!("could not assign it to a job object: {e}"))?;
    let status = unsafe { NtResumeProcess(HANDLE(child.as_raw_handle())) };
    if status < 0 {
        return Err(format!("could not resume it (status {status:#x})"));
    }
    Ok(tree)
}

/// Our own console, when it has no window and nothing else uses it. Starting another one
/// for every command takes about as long as the command itself. Otherwise a command gets its
/// own, so that it cannot write into a terminal or disturb the client or another command.
struct HiddenConsole {
    code_pages: (u32, u32),
    _alone: MutexGuard<'static, ()>,
}

impl HiddenConsole {
    fn borrow() -> Option<HiddenConsole> {
        use windows::Win32::System::Console::{
            GetConsoleCP, GetConsoleOutputCP, GetConsoleProcessList, GetConsoleWindow,
            SetConsoleCtrlHandler,
        };
        static IN_USE: Mutex<()> = Mutex::new(());
        // A command may send Ctrl+C to everything on its console.
        static IGNORES_BREAK: LazyLock<bool> =
            LazyLock::new(|| unsafe { SetConsoleCtrlHandler(Some(ignore_break), true) }.is_ok());
        let alone = match IN_USE.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let ours =
            unsafe { GetConsoleProcessList(&mut [0; 2]) == 1 && GetConsoleWindow().is_invalid() };
        (ours && *IGNORES_BREAK).then(|| HiddenConsole {
            code_pages: unsafe { (GetConsoleCP(), GetConsoleOutputCP()) },
            _alone: alone,
        })
    }
}

impl Drop for HiddenConsole {
    /// `chcp` in one command must not change how the next one writes.
    fn drop(&mut self) {
        use windows::Win32::System::Console::{SetConsoleCP, SetConsoleOutputCP};
        unsafe {
            let _ = SetConsoleCP(self.code_pages.0);
            let _ = SetConsoleOutputCP(self.code_pages.1);
        }
    }
}

unsafe extern "system" fn ignore_break(event: u32) -> windows::core::BOOL {
    use windows::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    (event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT).into()
}

/// Run a program to completion or until the timeout, which kills it and everything
/// it started. On a normal exit, programs it left in the background keep running.
fn run_capture(program: &str, args: &[&str], timeout_secs: u64) -> Result<Value, String> {
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, WaitForSingleObject,
    };
    let fail = |e: &dyn std::fmt::Display| format!("failed to launch {program}: {e}");
    let console = HiddenConsole::borrow();
    let window = if console.is_some() {
        Default::default()
    } else {
        CREATE_NO_WINDOW
    };
    // Suspended, so it cannot start children before it belongs to the job.
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags((window | CREATE_SUSPENDED).0)
        .spawn()
        .map_err(|e| fail(&e))?;
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        return Err(fail(&"no output pipes"));
    };
    let ready = (|| {
        let captures = (Capture::start(out)?, Capture::start(err)?);
        Ok::<_, String>((captures, contain(&child)?))
    })();
    let ((stdout, stderr), tree) = match ready {
        Ok(ready) => ready,
        Err(e) => {
            let _ = child.kill();
            return Err(fail(&e));
        }
    };

    let millis = timeout_secs.max(1).saturating_mul(1000);
    // u32::MAX would mean "wait forever".
    let millis = millis.min(u32::MAX as u64 - 1) as u32;
    let wait = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), millis) };
    let timed_out = wait != WAIT_OBJECT_0;
    let exit_code = if timed_out {
        drop(tree);
        None
    } else {
        tree.release();
        child
            .wait()
            .map_err(|e| format!("could not read the exit code: {e}"))?
            .code()
    };

    let deadline = Instant::now() + PIPE_GRACE;
    let (stdout, out_cut, out_open) = stdout.finish(deadline);
    let (stderr, err_cut, err_open) = stderr.finish(deadline);
    let mut result = json!({
        "exit_code": exit_code,
        "stdout": stdout,
        "stderr": stderr,
        "timed_out": timed_out,
    });
    if timed_out {
        result["timeout_seconds"] = json!(millis / 1000);
    }
    if out_cut || err_cut {
        result["truncated"] = json!(true);
    }
    if out_open || err_open {
        result["note"] = json!(
            "a background process still holds the output open; its later output is not shown"
        );
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------
/// Read at most `max_bytes` of a text file, cut at a character boundary.
pub fn read_file(path: &str, max_bytes: usize) -> Result<String, String> {
    let cap = max_bytes.min(READ_CAP);
    let file = std::fs::File::open(path).map_err(|e| format!("read failed: {e}"))?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut data = Vec::with_capacity(size.min(cap as u64 + 1) as usize);
    file.take(cap as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("read failed: {e}"))?;
    if data.len() <= cap {
        return Ok(String::from_utf8_lossy(&data).into_owned());
    }
    data.truncate(cap);
    data.truncate(utf8_floor(&data));
    Ok(format!(
        "{}\n...[truncated: first {} of {} bytes shown]",
        String::from_utf8_lossy(&data),
        data.len(),
        size.max(data.len() as u64 + 1)
    ))
}

pub fn write_file(path: &str, content: &str, overwrite: bool) -> Result<(), String> {
    if !overwrite && std::path::Path::new(path).exists() {
        return Err(format!("{path} already exists (set overwrite=true)"));
    }
    std::fs::write(path, content).map_err(|e| format!("write failed: {e}"))
}

pub fn list_directory(path: &str) -> Result<Value, String> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path).map_err(|e| format!("list failed: {e}"))? {
        let entry = entry.map_err(|e| format!("entry error: {e}"))?;
        let meta = entry.metadata().ok();
        entries.push(json!({
            "name": entry.file_name().to_string_lossy(),
            "is_dir": meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
        }));
    }
    Ok(json!({ "path": path, "entries": entries }))
}

// ---------------------------------------------------------------------------
// Processes
// ---------------------------------------------------------------------------
fn snapshot_processes() -> Result<Vec<(u32, String)>, String> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .map_err(|e| format!("snapshot failed: {e}"))?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                out.push((entry.th32ProcessID, name));
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    Ok(out)
}

/// List running processes (pid + exe name), optionally filtered by a name
/// substring, capped at `limit`.
pub fn list_processes(filter: Option<&str>, limit: usize) -> Result<Value, String> {
    let needle = filter.map(|f| f.to_lowercase());
    let mut procs: Vec<Value> = snapshot_processes()?
        .into_iter()
        .filter(|(_, name)| {
            needle
                .as_ref()
                .map(|n| name.to_lowercase().contains(n))
                .unwrap_or(true)
        })
        .map(|(pid, name)| json!({ "pid": pid, "name": name }))
        .collect();
    let total = procs.len();
    procs.truncate(limit.max(1));
    Ok(json!({ "count": total, "returned": procs.len(), "processes": procs }))
}

/// Terminate a process by pid, or by exe name (all matching). Returns killed pids.
pub fn kill_process(pid: Option<u32>, name: Option<&str>, force: bool) -> Result<Value, String> {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    let _ = force; // TerminateProcess is already forceful; flag kept for parity.

    let targets: Vec<u32> = if let Some(p) = pid {
        vec![p]
    } else if let Some(n) = name {
        let nl = n.to_lowercase();
        snapshot_processes()?
            .into_iter()
            .filter(|(_, pname)| {
                pname.to_lowercase() == nl || pname.to_lowercase() == format!("{nl}.exe")
            })
            .map(|(p, _)| p)
            .collect()
    } else {
        return Err("provide pid or name".into());
    };
    if targets.is_empty() {
        return Err("no matching process".into());
    }

    let mut killed = Vec::new();
    let mut errors = Vec::new();
    for p in targets {
        unsafe {
            match OpenProcess(PROCESS_TERMINATE, false, p) {
                Ok(h) => {
                    if TerminateProcess(h, 1).is_ok() {
                        killed.push(p);
                    } else {
                        errors.push(format!("pid {p}: terminate failed"));
                    }
                    let _ = CloseHandle(h);
                }
                Err(e) => errors.push(format!("pid {p}: {e}")),
            }
        }
    }
    Ok(json!({ "killed": killed, "errors": errors }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn powershell(script: &str, timeout: u64) -> Value {
        run_powershell(script, timeout).unwrap()
    }

    fn cmd(line: &str, timeout: u64) -> Value {
        run_command("cmd", &["/d".into(), "/c".into(), line.into()], timeout).unwrap()
    }

    /// The id the script printed as `child=<pid>=`, among the child's own output.
    fn child_pid(out: &str) -> u32 {
        let rest = out.split("child=").nth(1).expect(out);
        rest.split('=').next().unwrap().parse().expect(out)
    }

    fn is_running(pid: u32) -> bool {
        snapshot_processes().unwrap().iter().any(|(p, _)| *p == pid)
    }

    #[test]
    fn normal_command_keeps_its_fields() {
        let v = cmd("echo out& echo err 1>&2& exit 3", 60);
        assert_eq!(v["exit_code"], 3);
        assert_eq!(v["stdout"], "out\r\n");
        assert_eq!(v["stderr"].as_str().unwrap().trim(), "err");
        assert_eq!(v["timed_out"], false);
        assert!(v.get("truncated").is_none());
        assert!(run_command("no-such-program-oc", &[], 5).is_err());
    }

    #[test]
    fn stdin_is_empty() {
        let begun = Instant::now();
        let v = cmd("set /p x=& echo done", 60);
        assert_eq!(v["timed_out"], false);
        assert!(v["stdout"].as_str().unwrap().contains("done"));
        assert!(begun.elapsed() < Duration::from_secs(50));
    }

    #[test]
    fn timeout_returns_partial_output_and_kills_the_whole_tree() {
        let begun = Instant::now();
        let v = powershell(
            "$p = Start-Process -PassThru -NoNewWindow ping '-n 120 127.0.0.1'; \
             [Console]::Out.WriteLine(\"child=$($p.Id)=\"); [Console]::Out.Flush(); \
             Start-Sleep 120",
            12,
        );
        println!("timeout run took {:?}", begun.elapsed());
        assert_eq!(v["timed_out"], true);
        assert!(v["exit_code"].is_null());
        assert!(begun.elapsed() < Duration::from_secs(40));
        let out = v["stdout"].as_str().unwrap();
        let pid = child_pid(out);
        let begun = Instant::now();
        while is_running(pid) && begun.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!is_running(pid), "grandchild {pid} survived the timeout");
    }

    #[test]
    fn background_child_neither_blocks_us_nor_gets_killed() {
        let begun = Instant::now();
        // The grandchild inherits our pipes and outlives its parent.
        let v = powershell(
            "$p = Start-Process -PassThru -NoNewWindow ping '-n 30 127.0.0.1'; \"child=$($p.Id)=\"",
            60,
        );
        assert_eq!(v["timed_out"], false);
        assert_eq!(v["exit_code"], 0);
        assert!(
            begun.elapsed() < Duration::from_secs(25),
            "{:?}",
            begun.elapsed()
        );
        let out = v["stdout"].as_str().unwrap();
        let pid = child_pid(out);
        std::thread::sleep(Duration::from_millis(300));
        let alive = is_running(pid);
        let _ = kill_process(Some(pid), None, true);
        assert!(alive, "background process was killed on a normal return");
        assert!(v["note"].as_str().unwrap().contains("background"));
    }

    #[test]
    fn large_output_on_both_streams_does_not_deadlock() {
        let v = powershell(
            "$s = 'e' * 300000; [Console]::Error.Write($s); [Console]::Out.Write('first' + $s + 'last')",
            60,
        );
        assert_eq!(v["timed_out"], false);
        assert_eq!(v["truncated"], true);
        let out = v["stdout"].as_str().unwrap();
        assert!(out.starts_with("first") && out.ends_with("last"));
        assert!(out.contains("[truncated: 240009 bytes omitted]"));
        assert!(v["stderr"].as_str().unwrap().len() < OUTPUT_CAP + 100);
    }

    #[test]
    fn head_and_tail_are_cut_at_character_boundaries() {
        for cap in 2..40 {
            for text in [
                "\u{e4}\u{20ac}\u{1F600}x".repeat(20),
                "x\u{1F600}".repeat(30),
            ] {
                let mut whole = HeadTail::new(cap);
                whole.push(text.as_bytes());
                let mut bytewise = HeadTail::new(cap);
                for b in text.as_bytes() {
                    bytewise.push(&[*b]);
                }
                let shown = whole.text();
                assert_eq!(shown, bytewise.text());
                assert!(shown.contains("truncated"));
                assert!(!shown.contains('\u{fffd}'), "cap {cap}: {shown}");
            }
        }
        let mut small = HeadTail::new(10);
        small.push("\u{20ac}\u{20ac}\u{20ac}".as_bytes());
        assert_eq!(small.text(), "\u{20ac}\u{20ac}\u{20ac}");
    }

    #[test]
    fn console_decoding() {
        assert_eq!(
            decode_console("\u{e4}\u{20ac}".as_bytes()),
            "\u{e4}\u{20ac}"
        );
        assert_eq!(decode_console(b"\xEF\xBB\xBFhi"), "hi");
        assert_eq!(decode_console(&[0xFF, 0xFE, 0x68, 0, 0xE4, 0]), "h\u{e4}");
        let mixed = [" \u{e4}\u{e4}\u{e4} ".as_bytes(), &[0xFF]].concat();
        assert!(decode_console(&mixed).contains("\u{e4}\u{e4}\u{e4}"));
        // 0x81 is u-umlaut in the common western OEM pages 437 and 850.
        let oem = decode_console(b"gr\x81n");
        assert!(oem.starts_with("gr") && oem.ends_with('n'));
        if matches!(
            unsafe { windows::Win32::Globalization::GetOEMCP() },
            437 | 850
        ) {
            assert_eq!(oem, "gr\u{fc}n");
        }
    }

    #[test]
    fn read_file_is_bounded_and_utf8_safe() {
        let path = std::env::temp_dir().join(format!("oc-read-{}.txt", std::process::id()));
        std::fs::write(&path, "ab\u{20ac}cd").unwrap();
        let p = path.to_str().unwrap();
        let full = read_file(p, 7);
        let cut = read_file(p, 4);
        let unbounded = read_file(p, usize::MAX);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(full.unwrap(), "ab\u{20ac}cd");
        assert_eq!(unbounded.unwrap(), "ab\u{20ac}cd");
        assert_eq!(cut.unwrap(), "ab\n...[truncated: first 2 of 7 bytes shown]");
        assert!(read_file(p, 10).is_err());
    }
}
