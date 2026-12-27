use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const INTERRUPT_MSG: &str =
    "OpenControl was stopped by the user with the physical Escape key. \
Stop your work, do not call further OpenControl tools in this turn, and send a final message \
noting that the user stopped OpenControl.";

const ABANDONED_MSG: &str = "stopped: the caller of this action already gave up on it";

/// Longest uninterruptible slice of [`sleep`].
const SLICE: Duration = Duration::from_millis(10);

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static LAST_INPUT_MS: AtomicI64 = AtomicI64::new(0);
static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);
static RAW_ACTIVE: AtomicBool = AtomicBool::new(false);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Mark that synthetic input is happening now (suppresses the polling Escape watcher
/// for a short cooldown so an injected Escape isn't mistaken for a user interrupt).
/// The raw-input listener ignores this.
pub fn mark_input() {
    LAST_INPUT_MS.store(now_ms(), Ordering::Relaxed);
}

pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

pub fn clear_interrupt() {
    INTERRUPTED.store(false, Ordering::SeqCst);
}

/// Error if the user pressed Escape. Does not consume the interrupt.
pub fn check() -> Result<(), String> {
    if is_interrupted() {
        Err(INTERRUPT_MSG.into())
    } else {
        Ok(())
    }
}

/// [`check`], plus an error if the caller of the current worker job has given up.
pub fn check_job() -> Result<(), String> {
    check()?;
    if crate::worker::abandoned() {
        Err(ABANDONED_MSG.into())
    } else {
        Ok(())
    }
}

/// Sleep, but return an error within about 20 ms of an interrupt or of the current
/// worker job being abandoned.
pub fn sleep(duration: Duration) -> Result<(), String> {
    let begun = Instant::now();
    loop {
        check_job()?;
        let left = duration.saturating_sub(begun.elapsed());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(SLICE));
    }
}

/// True while the raw-input Escape listener is registered.
pub fn raw_listener_active() -> bool {
    RAW_ACTIVE.load(Ordering::SeqCst)
}

/// The parts of a raw keyboard event that decide whether the user pressed Escape.
struct RawKey {
    from_device: bool,
    vkey: u16,
    flags: u16,
    extra: u32,
}

/// Escape key-down that came from a keyboard device and not from `SendInput`.
///
/// Injected events carry no device handle in practice, but Microsoft does not
/// document that, so our own events are also recognised by their tag.
fn is_physical_escape(key: &RawKey) -> bool {
    const VK_ESCAPE: u16 = 0x1B;
    const RI_KEY_BREAK: u16 = 1;
    key.vkey == VK_ESCAPE
        && key.flags & RI_KEY_BREAK == 0
        && key.from_device
        && key.extra != crate::input::OWN_INPUT_TAG
}

/// Start the physical-Escape watchers once (idempotent).
pub fn spawn_escape_watcher() {
    if WATCHER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let raw = std::thread::Builder::new()
        .name("cu-escape-raw".into())
        .spawn(|| {
            if let Err(e) = listen_raw_input() {
                eprintln!("opencontrol: raw Escape listener unavailable, polling only: {e}");
            }
            RAW_ACTIVE.store(false, Ordering::SeqCst);
        });
    if let Err(e) = raw {
        eprintln!("opencontrol: raw Escape listener unavailable, polling only: {e}");
    }
    std::thread::spawn(|| {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
        loop {
            std::thread::sleep(std::time::Duration::from_millis(40));
            if now_ms() - LAST_INPUT_MS.load(Ordering::Relaxed) < 300 {
                continue; // ignore Escape right after our own input
            }
            let down = unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) };
            if (down as u16 & 0x8000) != 0 {
                INTERRUPTED.store(true, Ordering::SeqCst);
            }
        }
    });
}

/// Receive keyboard raw input for the whole session on a message-only window.
/// Returns only on failure or when the message loop ends.
fn listen_raw_input() -> windows::core::Result<()> {
    use windows::core::w;
    use windows::Win32::UI::Input::{
        RegisterRawInputDevices, HRAWINPUT, RAWINPUTDEVICE, RIDEV_INPUTSINK,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_INPUT,
    };
    crate::worker::init_dpi();
    unsafe {
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("OpenControl Escape listener"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            None,
            None,
        )?;
        RegisterRawInputDevices(
            &[RAWINPUTDEVICE {
                usUsagePage: 0x01, // generic desktop
                usUsage: 0x06,     // keyboard
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            }],
            std::mem::size_of::<RAWINPUTDEVICE>() as u32,
        )?;
        RAW_ACTIVE.store(true, Ordering::SeqCst);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if msg.message == WM_INPUT {
                if let Some(key) = read_raw_key(HRAWINPUT(msg.lParam.0 as *mut _)) {
                    if is_physical_escape(&key) {
                        INTERRUPTED.store(true, Ordering::SeqCst);
                    }
                }
            }
            DispatchMessageW(&msg);
        }
        Err(windows::core::Error::from_win32())
    }
}

fn read_raw_key(handle: windows::Win32::UI::Input::HRAWINPUT) -> Option<RawKey> {
    use windows::Win32::UI::Input::{
        GetRawInputData, RAWINPUT, RAWINPUTHEADER, RID_INPUT, RIM_TYPEKEYBOARD,
    };
    let mut raw = RAWINPUT::default();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    unsafe {
        let got = GetRawInputData(
            handle,
            RID_INPUT,
            Some(&mut raw as *mut _ as *mut _),
            &mut size,
            std::mem::size_of::<RAWINPUTHEADER>() as u32,
        );
        if got == 0 || got == u32::MAX || raw.header.dwType != RIM_TYPEKEYBOARD.0 {
            return None;
        }
        let key = raw.data.keyboard;
        Some(RawKey {
            from_device: !raw.header.hDevice.0.is_null(),
            vkey: key.VKey,
            flags: key.Flags,
            extra: key.ExtraInformation,
        })
    }
}

/// Serialises tests that touch the process-wide interrupt flag.
#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_interrupt();
    guard
}

#[cfg(test)]
pub(crate) fn trip_for_test() {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn escape_down() -> RawKey {
        RawKey {
            from_device: true,
            vkey: 0x1B,
            flags: 0,
            extra: 0,
        }
    }

    #[test]
    fn only_a_physical_escape_press_counts() {
        assert!(is_physical_escape(&escape_down()));
        // E0/E1 prefix bits do not hide a press.
        assert!(is_physical_escape(&RawKey {
            flags: 2,
            ..escape_down()
        }));
        assert!(!is_physical_escape(&RawKey {
            flags: 1,
            ..escape_down()
        }));
        assert!(!is_physical_escape(&RawKey {
            flags: 3,
            ..escape_down()
        }));
        assert!(!is_physical_escape(&RawKey {
            from_device: false,
            ..escape_down()
        }));
        assert!(!is_physical_escape(&RawKey {
            vkey: 0x0D,
            ..escape_down()
        }));
        assert!(!is_physical_escape(&RawKey {
            extra: crate::input::OWN_INPUT_TAG,
            ..escape_down()
        }));
    }

    #[test]
    fn physical_escape_ignores_the_own_input_cooldown() {
        mark_input();
        assert!(is_physical_escape(&escape_down()));
    }

    #[test]
    fn check_does_not_consume() {
        let _lock = test_lock();
        assert!(check().is_ok());
        trip_for_test();
        assert_eq!(check(), Err(INTERRUPT_MSG.to_string()));
        assert_eq!(check(), Err(INTERRUPT_MSG.to_string()));
        clear_interrupt();
        assert!(check().is_ok());
    }

    #[test]
    fn sleep_runs_full_length_and_wakes_on_interrupt() {
        let _lock = test_lock();
        let begun = Instant::now();
        sleep(Duration::from_millis(35)).unwrap();
        assert!(begun.elapsed() >= Duration::from_millis(35));

        let tripper = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(60));
            trip_for_test();
            Instant::now()
        });
        assert_eq!(
            sleep(Duration::from_secs(30)),
            Err(INTERRUPT_MSG.to_string())
        );
        let woke = Instant::now();
        let latency = woke.saturating_duration_since(tripper.join().unwrap());
        println!("interrupt latency: {latency:?}");
        // Generous bound for a loaded build machine; the slice itself is 10 ms.
        assert!(latency < Duration::from_millis(500), "{latency:?}");
        clear_interrupt();
    }

    #[test]
    fn raw_listener_registers() {
        spawn_escape_watcher();
        let begun = Instant::now();
        while !raw_listener_active() && begun.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(raw_listener_active());
    }
}
