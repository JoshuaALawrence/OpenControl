pub mod keysym;
use std::sync::atomic::{AtomicU8, Ordering};
use std::{thread, time::Duration};
#[cfg(not(test))]
use windows::Win32::Foundation::{GetLastError, POINT};
#[cfg(not(test))]
use windows::Win32::UI::Input::KeyboardAndMouse::SendInput;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
    VK_ESCAPE, VK_RETURN, VK_TAB,
};
#[cfg(not(test))]
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::interrupt;

const WHEEL_DELTA: i32 = 120;
const PAUSE: Duration = Duration::from_millis(8);

/// `dwExtraInfo` of every key event sent by OpenControl, so the raw-input Escape
/// listener can never mistake one for the user's key press.
pub const OWN_INPUT_TAG: u32 = 0x4F43_4B31;

/// Mouse buttons left down on purpose through [`mouse_button`] (bit = `Button::bit`).
static BUTTONS_DOWN: AtomicU8 = AtomicU8::new(0);

/// Stop between two events if the user pressed Escape or the caller gave up.
fn proceed() -> Result<(), String> {
    interrupt::check_job().inspect_err(|_| release_if_interrupted())
}

fn wait(duration: Duration) -> Result<(), String> {
    interrupt::sleep(duration).inspect_err(|_| release_if_interrupted())
}

fn pause() -> Result<(), String> {
    wait(PAUSE)
}

// An abandoned job must not do this: a newer job may be the one holding the button.
fn release_if_interrupted() {
    if interrupt::is_interrupted() {
        release_held_buttons();
    }
}

/// Release every mouse button that an earlier `mouse_button("down")` left pressed.
/// Call this when an interrupt ends the session's work.
pub fn release_held_buttons() {
    let down = BUTTONS_DOWN.swap(0, Ordering::SeqCst);
    for button in [Button::Left, Button::Right, Button::Middle] {
        if down & button.bit() != 0
            && let Err(e) = release(button.up())
        {
            eprintln!("opencontrol: could not release a held mouse button: {e}");
        }
    }
}

/// Fewer events were inserted than sent.
#[derive(Debug)]
struct Short {
    inserted: usize,
    sent: usize,
    code: u32,
}

impl From<Short> for String {
    fn from(s: Short) -> String {
        format!(
            "Windows accepted only {} of {} input events (error {}). Likely causes: the target \
             window runs as administrator while OpenControl does not (Windows blocks such \
             input), or a secure desktop such as a UAC prompt or the lock screen is active.",
            s.inserted, s.sent, s.code
        )
    }
}

#[cfg(not(test))]
fn insert(inputs: &[INPUT]) -> Result<(), Short> {
    let (inserted, code) = unsafe {
        let n = SendInput(inputs, std::mem::size_of::<INPUT>() as i32) as usize;
        (
            n,
            if n < inputs.len() {
                GetLastError().0
            } else {
                0
            },
        )
    };
    if inserted < inputs.len() {
        return Err(Short {
            inserted,
            sent: inputs.len(),
            code,
        });
    }
    Ok(())
}

// Unit tests record events here instead of sending them to Windows.
#[cfg(test)]
use tests::{cursor_pos, insert};

fn send(input: INPUT) -> Result<(), String> {
    insert(&[input]).map_err(String::from)
}

/// Send a mouse event that does nothing: no movement, button or wheel. It makes
/// OpenControl the source of the last input, which lets it change the foreground window.
pub fn claim_last_input() -> Result<(), String> {
    send(INPUT {
        r#type: INPUT_MOUSE,
        ..Default::default()
    })
}

/// Send a release event, retrying briefly: a stuck button or modifier is worse than
/// a short delay.
fn release(up: INPUT) -> Result<(), String> {
    let mut result = send(up);
    for _ in 0..3 {
        if result.is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
        result = send(up);
    }
    result
}

/// Press and release in one call, so nothing can come between the two.
fn tap(down: INPUT, up: INPUT) -> Result<(), String> {
    insert(&[down, up]).map_err(|short| {
        if short.inserted == 1 {
            let _ = release(up);
        }
        short.into()
    })
}

/// Buttons and keys currently pressed by one action. Whatever is still held is
/// released on drop: early return, interrupt or panic.
#[derive(Default)]
struct Held(Vec<INPUT>);

impl Held {
    fn press(&mut self, (down, up): (INPUT, INPUT)) -> Result<(), String> {
        send(down)?;
        self.0.push(up);
        Ok(())
    }

    /// Release everything in reverse order, with the normal pause after each event.
    fn release_all(&mut self) -> Result<(), String> {
        let mut result = Ok(());
        while let Some(up) = self.0.pop() {
            result = result.and(release(up));
            thread::sleep(PAUSE);
        }
        result
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        while let Some(up) = self.0.pop() {
            if let Err(e) = release(up) {
                eprintln!("opencontrol: could not release a held key or button: {e}");
            }
        }
    }
}

fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OWN_INPUT_TAG as usize,
            },
        },
    }
}

/// Move the cursor to an absolute virtual-desktop pixel using normalized coords.
pub fn move_abs(x: i32, y: i32) -> Result<(), String> {
    proceed()?;
    let (xv, yv, cx, cy) = virtual_screen();
    let cx = (cx - 1).max(1);
    let cy = (cy - 1).max(1);
    let nx = ((x as i64 - xv as i64) * 65535 / cx as i64) as i32;
    let ny = ((y as i64 - yv as i64) * 65535 / cy as i64) as i32;
    send(mouse_input(
        nx,
        ny,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    ))?;
    pause()
}

/// Current cursor position in physical screen pixels.
#[cfg(not(test))]
fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.ok()?;
    Some((pt.x, pt.y))
}

/// Jump to a target, doing nothing if the cursor is already there.
fn jump(x: i32, y: i32) -> Result<(), String> {
    if cursor_pos() == Some((x, y)) {
        return proceed();
    }
    move_abs(x, y)
}

/// Move to a target with cubic ease-out interpolation (~60 Hz), like a human hand.
pub fn move_smooth(x: i32, y: i32) -> Result<(), String> {
    let Some((sx, sy)) = cursor_pos() else {
        return move_abs(x, y);
    };
    let dx = x as f64 - sx as f64;
    let dy = y as f64 - sy as f64;
    let dist = (dx * dx + dy * dy).sqrt();
    if dist < 8.0 {
        return jump(x, y);
    }
    // ~1 frame per 40px, clamped to [6, 18] frames (~50-150ms total).
    let frames = ((dist / 40.0).round() as i32).clamp(6, 18);
    for i in 1..=frames {
        let t = i as f64 / frames as f64;
        let eased = 1.0 - (1.0 - t).powi(3); // cubic ease-out
        let cx = sx as f64 + dx * eased;
        let cy = sy as f64 + dy * eased;
        move_abs(cx.round() as i32, cy.round() as i32)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    fn parse(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "right" | "r" => Button::Right,
            "middle" | "m" => Button::Middle,
            _ => Button::Left,
        }
    }

    fn bit(self) -> u8 {
        1 << self as u8
    }

    fn down(self) -> INPUT {
        let flags = match self {
            Button::Left => MOUSEEVENTF_LEFTDOWN,
            Button::Right => MOUSEEVENTF_RIGHTDOWN,
            Button::Middle => MOUSEEVENTF_MIDDLEDOWN,
        };
        mouse_input(0, 0, 0, flags)
    }

    fn up(self) -> INPUT {
        let flags = match self {
            Button::Left => MOUSEEVENTF_LEFTUP,
            Button::Right => MOUSEEVENTF_RIGHTUP,
            Button::Middle => MOUSEEVENTF_MIDDLEUP,
        };
        mouse_input(0, 0, 0, flags)
    }

    fn events(self) -> (INPUT, INPUT) {
        (self.down(), self.up())
    }
}

/// Click at an absolute screen pixel (cursor eases to the target first).
pub fn click(x: i32, y: i32, button: &str, count: u32) -> Result<(), String> {
    interrupt::mark_input();
    move_smooth(x, y)?;
    let events = Button::parse(button).events();
    let mut held = Held::default();
    for _ in 0..count.max(1) {
        proceed()?;
        held.press(events)?;
        pause()?;
        held.release_all()?;
    }
    Ok(())
}

/// Press-drag-release from one absolute screen pixel to another. If interrupted, the
/// button is released where the cursor is at that moment.
pub fn drag(from: (i32, i32), to: (i32, i32), button: &str) -> Result<(), String> {
    interrupt::mark_input();
    jump(from.0, from.1)?;
    let mut held = Held::default();
    held.press(Button::parse(button).events())?;
    pause()?;
    // A few interpolated steps make drags land reliably in most apps.
    let steps = 24;
    for i in 1..=steps {
        let x = from.0 + (to.0 - from.0) * i / steps;
        let y = from.1 + (to.1 - from.1) * i / steps;
        move_abs(x, y)?;
    }
    held.release_all()
}

/// Scroll wheel at an absolute screen pixel. Deltas are in wheel notches; positive is
/// down and right.
pub fn scroll(x: i32, y: i32, scroll_x: i32, scroll_y: i32) -> Result<(), String> {
    interrupt::mark_input();
    jump(x, y)?;
    for (notches, wheel) in [
        // The wheel itself counts up as positive.
        (scroll_y.saturating_neg(), MOUSEEVENTF_WHEEL),
        (scroll_x, MOUSEEVENTF_HWHEEL),
    ] {
        if notches != 0 {
            proceed()?;
            send(mouse_input(
                0,
                0,
                notches.saturating_mul(WHEEL_DELTA),
                wheel,
            ))?;
            pause()?;
        }
    }
    Ok(())
}

/// Type arbitrary Unicode text into the focused control.
pub fn type_text(text: &str) -> Result<(), String> {
    type_text_paced(text, 0)
}

/// Upper bound for how long [`type_text_paced`] may take, for use as a job deadline.
pub fn type_text_limit(text: &str, per_key_delay_ms: u64) -> Duration {
    let units = text.encode_utf16().count() as u32;
    // Allow for sleeps that overrun on a busy machine.
    let per_unit = Duration::from_millis(per_key_delay_ms.saturating_add(per_key_delay_ms / 4))
        .saturating_add(Duration::from_millis(2));
    crate::worker::DEFAULT_LIMIT.saturating_add(per_unit.saturating_mul(units))
}

/// The key events for one character. Line breaks and tabs become real key presses,
/// because many controls ignore them as injected characters.
fn char_events(c: char) -> Vec<(INPUT, INPUT)> {
    let vk = match c {
        '\n' => VK_RETURN,
        '\t' => VK_TAB,
        _ => {
            return c
                .encode_utf16(&mut [0; 2])
                .iter()
                .map(|&unit| {
                    (
                        key_input(0, unit, KEYEVENTF_UNICODE),
                        key_input(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                    )
                })
                .collect();
        }
    };
    vec![key_events(vk.0, false)]
}

/// Type text with an optional per-character delay (ms).
///
/// A small delay is a reliability fallback for apps that drop characters from a
/// fast `SendInput` burst (some Electron / web views debounce keystrokes).
pub fn type_text_paced(text: &str, per_key_delay_ms: u64) -> Result<(), String> {
    interrupt::mark_input();
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let delay = Duration::from_millis(per_key_delay_ms);
    for (typed, c) in text.chars().enumerate() {
        proceed()?;
        let mut paced = Ok(());
        // An interrupt waits for the second half of a surrogate pair, so no broken
        // character is left behind.
        for (down, up) in char_events(c) {
            tap(down, up).map_err(|e| format!("{e} Stopped after typing {typed} characters."))?;
            if per_key_delay_ms > 0 {
                paced = paced.and(wait(delay));
            }
        }
        paced?;
    }
    Ok(())
}

fn key_events(vk: u16, extended: bool) -> (INPUT, INPUT) {
    let flags = if extended {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    (
        key_input(vk, 0, flags),
        key_input(vk, 0, flags | KEYEVENTF_KEYUP),
    )
}

#[derive(Debug, PartialEq)]
enum ChordStep {
    /// Press and keep down until the chord ends.
    Hold(u16, bool),
    Tap(u16, bool),
    /// No virtual key is known: type the character.
    Type(char),
}

/// Turn a `+`-separated chord into steps, rejecting unknown keys before anything
/// is pressed.
fn parse_chord(spec: &str) -> Result<Vec<ChordStep>, String> {
    // Split on '+', but treat a trailing empty token (from "ctrl++") as the '+' key.
    let mut tokens: Vec<&str> = Vec::new();
    for (i, part) in spec.split('+').enumerate() {
        let part = part.trim();
        if !part.is_empty() {
            tokens.push(part);
        } else if i > 0 {
            tokens.push("equal"); // '+' lives on the '=' key
        }
    }
    if tokens.is_empty() {
        return Err("empty key chord".into());
    }
    let last = tokens.len() - 1;
    tokens
        .iter()
        .enumerate()
        .map(|(i, tok)| {
            if let Some((vk, ext)) = keysym::resolve(tok) {
                return Ok(if keysym::is_modifier(tok) && i != last {
                    ChordStep::Hold(vk, ext)
                } else {
                    ChordStep::Tap(vk, ext)
                });
            }
            let mut chars = tok.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Ok(ChordStep::Type(c)),
                _ => Err(format!("unknown key: {tok}")),
            }
        })
        .collect()
}

/// Press a `+`-separated chord such as `Control_L+Shift_L+period`.
pub fn press_chord(spec: &str) -> Result<(), String> {
    interrupt::mark_input();
    let steps = parse_chord(spec)?;
    let mut modifiers = Held::default();
    for step in steps {
        proceed()?;
        match step {
            ChordStep::Hold(vk, ext) => {
                modifiers.press(key_events(vk, ext))?;
                pause()?;
            }
            ChordStep::Tap(vk, ext) => {
                let mut key = Held::default();
                key.press(key_events(vk, ext))?;
                pause()?;
                key.release_all()?;
            }
            ChordStep::Type(c) => type_text(c.encode_utf8(&mut [0; 4]))?,
        }
    }
    modifiers.release_all()
}

/// Press or release a single mouse button (optionally moving to a point first),
/// for composing custom press-hold-release sequences.
pub fn mouse_button(action: &str, button: &str, at: Option<(i32, i32)>) -> Result<(), String> {
    interrupt::mark_input();
    let press = match action.trim().to_ascii_lowercase().as_str() {
        "down" | "press" => true,
        "up" | "release" => false,
        other => return Err(format!("mouse action must be down|up, got {other}")),
    };
    let button = Button::parse(button);
    if let Some((x, y)) = at {
        move_smooth(x, y)?;
    }
    proceed()?;
    if press {
        send(button.down())?;
        BUTTONS_DOWN.fetch_or(button.bit(), Ordering::SeqCst);
    } else {
        release(button.up())?;
        BUTTONS_DOWN.fetch_and(!button.bit(), Ordering::SeqCst);
    }
    pause()
}

/// Hold a set of keys down for `seconds`, then release in reverse order.
pub fn hold_keys(keys: &[String], seconds: f64) -> Result<(), String> {
    interrupt::mark_input();
    if seconds.is_nan() {
        return Err("seconds must be a number".into());
    }
    let resolved = keys
        .iter()
        .map(|k| keysym::resolve(k).ok_or_else(|| format!("unknown key: {k}")))
        .collect::<Result<Vec<_>, _>>()?;
    let mut held = Held::default();
    for &(vk, ext) in &resolved {
        proceed()?;
        held.press(key_events(vk, ext))?;
        pause()?;
    }
    let mut left = Duration::from_secs_f64(seconds.clamp(0.0, 30.0));
    // While we hold Escape ourselves, the polling watcher cannot tell it from the
    // user's key; the raw-input listener still can.
    let holds_escape = resolved.iter().any(|&(vk, _)| vk == VK_ESCAPE.0);
    while !left.is_zero() {
        if holds_escape {
            interrupt::mark_input();
        }
        let slice = left.min(Duration::from_millis(100));
        wait(slice)?;
        left -= slice;
    }
    held.release_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static LOG: RefCell<Vec<INPUT>> = const { RefCell::new(Vec::new()) };
        static CURSOR: Cell<Option<(i32, i32)>> = const { Cell::new(Some((100, 100))) };
        /// Trip the interrupt once this many events were recorded.
        static TRIP_AT: Cell<usize> = const { Cell::new(usize::MAX) };
        /// Reject presses and moves once this many events were recorded; releases pass.
        static REJECT_FROM: Cell<usize> = const { Cell::new(usize::MAX) };
        static PANIC_AT: Cell<usize> = const { Cell::new(usize::MAX) };
    }

    pub(super) fn cursor_pos() -> Option<(i32, i32)> {
        CURSOR.get()
    }

    pub(super) fn insert(inputs: &[INPUT]) -> Result<(), Short> {
        for (i, input) in inputs.iter().enumerate() {
            let n = LOG.with_borrow(Vec::len);
            if n >= REJECT_FROM.get() && !name(input).ends_with('-') {
                return Err(Short {
                    inserted: i,
                    sent: inputs.len(),
                    code: 5,
                });
            }
            if n == PANIC_AT.get() {
                PANIC_AT.set(usize::MAX);
                panic!("test panic");
            }
            LOG.with_borrow_mut(|l| l.push(*input));
            if n + 1 == TRIP_AT.get() {
                interrupt::trip_for_test();
            }
        }
        Ok(())
    }

    /// `L+`/`L-` buttons, `move`, `wheel:n`, `u0041+` Unicode units, `k1B+` keys.
    fn name(input: &INPUT) -> String {
        unsafe {
            if input.r#type == INPUT_MOUSE {
                let mi = input.Anonymous.mi;
                let f = mi.dwFlags;
                return match f {
                    MOUSEEVENTF_LEFTDOWN => "L+".into(),
                    MOUSEEVENTF_LEFTUP => "L-".into(),
                    MOUSEEVENTF_RIGHTDOWN => "R+".into(),
                    MOUSEEVENTF_RIGHTUP => "R-".into(),
                    MOUSEEVENTF_MIDDLEDOWN => "M+".into(),
                    MOUSEEVENTF_MIDDLEUP => "M-".into(),
                    MOUSEEVENTF_WHEEL => format!("wheel:{}", mi.mouseData as i32),
                    MOUSEEVENTF_HWHEEL => format!("hwheel:{}", mi.mouseData as i32),
                    _ => "move".into(),
                };
            }
            let ki = input.Anonymous.ki;
            assert_eq!(ki.dwExtraInfo, OWN_INPUT_TAG as usize);
            let sign = if ki.dwFlags.contains(KEYEVENTF_KEYUP) {
                '-'
            } else {
                '+'
            };
            if ki.dwFlags.contains(KEYEVENTF_UNICODE) {
                format!("u{:04X}{sign}", ki.wScan)
            } else {
                format!("k{:02X}{sign}", ki.wVk.0)
            }
        }
    }

    fn log() -> Vec<String> {
        LOG.with_borrow_mut(|l| l.drain(..).map(|i| name(&i)).collect())
    }

    /// Every press has a matching later release.
    fn assert_balanced(events: &[String]) {
        for (i, e) in events.iter().enumerate() {
            if let Some(key) = e.strip_suffix('+') {
                let up = format!("{key}-");
                assert!(events[i..].contains(&up), "{key} stuck in {events:?}");
            }
        }
    }

    #[test]
    fn claiming_the_last_input_moves_and_presses_nothing() {
        claim_last_input().unwrap();
        let sent = LOG.take();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].r#type, INPUT_MOUSE);
        assert_eq!(unsafe { sent[0].Anonymous.mi }, MOUSEINPUT::default());
    }

    #[test]
    fn click_sends_balanced_pairs_and_skips_a_needless_move() {
        let _lock = interrupt::test_lock();
        click(100, 100, "left", 2).unwrap();
        assert_eq!(log(), ["L+", "L-", "L+", "L-"]);
        click(103, 100, "right", 1).unwrap();
        assert_eq!(log(), ["move", "R+", "R-"]);
        click(900, 100, "middle", 1).unwrap();
        let events = log();
        assert_eq!(events.iter().filter(|e| *e == "move").count(), 18);
        assert_eq!(events[18..], ["M+", "M-"]);
    }

    #[test]
    fn interrupt_stops_every_action_and_releases_what_is_held() {
        let _lock = interrupt::test_lock();
        type Action = Box<dyn Fn() -> Result<(), String>>;
        let actions: Vec<(&str, usize, Action)> = vec![
            ("move", 18, Box::new(|| move_smooth(2000, 100))),
            ("click", 60, Box::new(|| click(100, 100, "left", 30))),
            ("drag", 27, Box::new(|| drag((0, 0), (500, 500), "left"))),
            ("scroll", 3, Box::new(|| scroll(5, 5, 1, 1))),
            ("type", 100, Box::new(|| type_text(&"x".repeat(50)))),
            (
                "paced",
                100,
                Box::new(|| type_text_paced(&"x".repeat(50), 1)),
            ),
            ("chord", 6, Box::new(|| press_chord("ctrl+shift+a"))),
            (
                "hold",
                4,
                Box::new(|| hold_keys(&["ctrl".into(), "a".into()], 0.05)),
            ),
        ];
        for (what, total, action) in &actions {
            action().unwrap();
            assert_eq!(log().len(), *total, "{what}");
            for at in 1..*total {
                TRIP_AT.set(at);
                let result = action();
                TRIP_AT.set(usize::MAX);
                let events = log();
                assert_balanced(&events);
                // The last releases of a finished action are not turned into an error.
                if events.len() < *total {
                    assert_eq!(result, Err(interrupt::INTERRUPT_MSG.to_string()), "{what}");
                }
                let pressed_after = events[at..].iter().filter(|e| !e.ends_with('-')).count();
                assert_eq!(
                    pressed_after, 0,
                    "{what} went on after event {at}: {events:?}"
                );
                interrupt::clear_interrupt();
            }
        }
    }

    #[test]
    fn held_input_is_released_on_panic() {
        let _lock = interrupt::test_lock();
        PANIC_AT.set(2);
        let r = std::panic::catch_unwind(|| press_chord("ctrl+shift+a"));
        assert!(r.is_err());
        assert_eq!(log(), ["k11+", "k10+", "k10-", "k11-"]);
    }

    #[test]
    fn rejected_events_give_a_helpful_error_and_release() {
        let _lock = interrupt::test_lock();
        REJECT_FROM.set(0);
        let err = click(100, 100, "left", 1).unwrap_err();
        assert!(err.contains("administrator") && err.contains("secure desktop"));
        assert!(log().is_empty());
        REJECT_FROM.set(1);
        assert!(press_chord("ctrl+a").is_err());
        assert_eq!(log(), ["k11+", "k11-"]);
        REJECT_FROM.set(4);
        let err = type_text("abcd").unwrap_err();
        assert!(err.contains("after typing 2 characters"), "{err}");
        assert_eq!(log().len(), 4);
        REJECT_FROM.set(usize::MAX);
    }

    #[test]
    fn typing_uses_real_keys_for_breaks_and_keeps_surrogates_together() {
        let _lock = interrupt::test_lock();
        type_text("a\r\nb\rc\n\t").unwrap();
        assert_eq!(
            log(),
            [
                "u0061+", "u0061-", "k0D+", "k0D-", "u0062+", "u0062-", "k0D+", "k0D-", "u0063+",
                "u0063-", "k0D+", "k0D-", "k09+", "k09-"
            ]
        );
        // Interrupted during the first half: the second half still goes out.
        TRIP_AT.set(1);
        assert!(type_text_paced("\u{1F600}x", 5).is_err());
        TRIP_AT.set(usize::MAX);
        interrupt::clear_interrupt();
        assert_eq!(log(), ["uD83D+", "uD83D-", "uDE00+", "uDE00-"]);
    }

    #[test]
    fn chords_parse_before_anything_is_pressed() {
        let _lock = interrupt::test_lock();
        assert!(press_chord("ctrl+nosuchkey").is_err());
        assert!(hold_keys(&["ctrl".into(), "nosuchkey".into()], 1.0).is_err());
        assert!(hold_keys(&["ctrl".into()], f64::NAN).is_err());
        assert!(mouse_button("sideways", "left", Some((900, 900))).is_err());
        assert!(log().is_empty());
        assert!(parse_chord("").is_err());
        let plus = keysym::resolve("equal").unwrap();
        let ctrl = keysym::resolve("ctrl").unwrap();
        assert_eq!(
            parse_chord("ctrl++").unwrap()[..2],
            [
                ChordStep::Hold(ctrl.0, ctrl.1),
                ChordStep::Tap(plus.0, plus.1)
            ]
        );
        assert_eq!(
            parse_chord("ctrl").unwrap(),
            [ChordStep::Tap(ctrl.0, ctrl.1)]
        );
        assert_eq!(parse_chord("\u{e9}").unwrap(), [ChordStep::Type('\u{e9}')]);
    }

    #[test]
    fn deliberate_mouse_down_is_released_by_an_interrupt() {
        let _lock = interrupt::test_lock();
        mouse_button("down", "left", None).unwrap();
        assert_eq!(log(), ["L+"]);
        interrupt::trip_for_test();
        assert!(move_smooth(500, 500).is_err());
        interrupt::clear_interrupt();
        assert_eq!(log(), ["L-"]);
        mouse_button("down", "right", None).unwrap();
        mouse_button("up", "right", None).unwrap();
        release_held_buttons();
        assert_eq!(log(), ["R+", "R-"]);
    }

    #[test]
    fn abandoned_job_stops_typing() {
        let _lock = interrupt::test_lock();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let w = crate::worker::Worker::new();
        let limit = Duration::from_millis(100);
        let r = rt.block_on(w.run_for(limit, move || {
            let r = type_text_paced(&"x".repeat(5000), 5);
            let _ = tx.send((r, log()));
        }));
        assert!(r.is_err());
        let (inner, events) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(inner.unwrap_err().contains("gave up"));
        assert!(events.len() < 2000);
        assert_balanced(&events);
    }

    #[test]
    fn typing_deadline_grows_with_the_text() {
        let base = crate::worker::DEFAULT_LIMIT;
        assert_eq!(type_text_limit("", 50), base);
        assert!(type_text_limit(&"x".repeat(2000), 50) > base + Duration::from_secs(100));
        assert!(type_text_limit("abc", u64::MAX) > base);
    }
}
