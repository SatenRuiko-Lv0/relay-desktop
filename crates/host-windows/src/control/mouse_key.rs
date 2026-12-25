use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use core_proto::{KeyEvent, MouseButton, MouseButtonEvent, MouseMoveAbs, MouseMoveRel, MouseWheel};

use crate::capture::CaptureBounds;
use crate::error::HostError;
use crate::system_ops::{self, ServiceRequest};

/// Returns `true` when the current Windows process holds administrator elevation
/// (required by Windows UIPI to inject mouse/keyboard/touch into elevated windows).
pub fn is_process_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| {
        #[cfg(windows)]
        {
            unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
        }
        #[cfg(not(windows))]
        {
            false
        }
    })
}

#[cfg(windows)]
pub(crate) fn cached_virtual_screen_rect(bounds: CaptureBounds) -> (i32, i32, i32, i32) {
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    struct VScreenCache {
        bounds: CaptureBounds,
        rect: (i32, i32, i32, i32),
        refreshed_at: Instant,
    }
    static CACHE: OnceLock<Mutex<Option<VScreenCache>>> = OnceLock::new();
    let cell = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = guard.as_ref() {
        if c.bounds == bounds && c.refreshed_at.elapsed() < Duration::from_secs(2) {
            return c.rect;
        }
    }
    let rect = unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        (vx, vy, vw, vh)
    };
    *guard = Some(VScreenCache {
        bounds,
        rect,
        refreshed_at: Instant::now(),
    });
    rect
}

pub struct MouseKeyHandler {
    dry_run: bool,
    blocked_inputs: AtomicU64,
    uipi_blocked_seq: Arc<AtomicU32>,
    pressed_buttons: AtomicU8,
    pressed_keys: Mutex<BTreeSet<(u16, u16)>>,
    capture_bounds: Arc<RwLock<CaptureBounds>>,
}

const fn mouse_button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1 << 0,
        MouseButton::Right => 1 << 1,
        MouseButton::Middle => 1 << 2,
        MouseButton::X1 => 1 << 3,
        MouseButton::X2 => 1 << 4,
    }
}

const ALL_MOUSE_BUTTONS: [MouseButton; 5] = [
    MouseButton::Left,
    MouseButton::Right,
    MouseButton::Middle,
    MouseButton::X1,
    MouseButton::X2,
];

impl MouseKeyHandler {
    pub fn new(dry_run: bool) -> Self {
        Self::with_capture_bounds(dry_run, Arc::new(RwLock::new(CaptureBounds::primary_default())))
    }

    pub fn with_capture_bounds(
        dry_run: bool,
        capture_bounds: Arc<RwLock<CaptureBounds>>,
    ) -> Self {
        Self::with_capture_bounds_and_uipi(dry_run, capture_bounds, Arc::new(AtomicU32::new(0)))
    }

    pub fn with_capture_bounds_and_uipi(
        dry_run: bool,
        capture_bounds: Arc<RwLock<CaptureBounds>>,
        uipi_blocked_seq: Arc<AtomicU32>,
    ) -> Self {
        Self {
            dry_run,
            blocked_inputs: AtomicU64::new(0),
            uipi_blocked_seq,
            pressed_buttons: AtomicU8::new(0),
            pressed_keys: Mutex::new(BTreeSet::new()),
            capture_bounds,
        }
    }

    pub fn pressed_buttons_mask(&self) -> u8 {
        self.pressed_buttons.load(Ordering::Acquire)
    }

    /// Returns a sorted snapshot of normalized `(scancode, vk)` pairs currently held down.
    pub fn pressed_keys(&self) -> Vec<(u16, u16)> {
        self.pressed_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect()
    }

    /// Returns the number of keyboard keys currently held down by this remote session.
    pub fn pressed_keys_count(&self) -> usize {
        self.pressed_keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Releases any mouse buttons currently held down by this remote session so disconnects or
    /// live monitor switches never leave a stuck OS mouse button.
    pub fn release_all_buttons(&self) {
        let mask = self.pressed_buttons.swap(0, Ordering::AcqRel);
        if mask == 0 || self.dry_run {
            return;
        }
        #[cfg(windows)]
        {
            let route_via_service =
                should_route_via_service_locked() || system_ops::is_pointer_target_elevated(None);
            for btn in ALL_MOUSE_BUTTONS {
                if (mask & mouse_button_bit(btn)) != 0 {
                    if route_via_service {
                        let req = ServiceRequest::MouseButton {
                            button: btn as u8,
                            pressed: false,
                        };
                        if system_ops::forward_service_input(&req).is_ok() {
                            continue;
                        }
                    }
                    let _ = win_impl::send_mouse_button(btn, false, &self.blocked_inputs);
                }
            }
        }
    }

    /// Releases every keyboard key currently held down by this remote session (`INP-01`),
    /// returning the synthesized `KEYEVENTF_KEYUP` `KeyEvent` list so disconnects, takeovers,
    /// new authentications, and live monitor switches never leave Ctrl/Alt/Shift/Win stuck.
    pub fn release_all_keys(&self) -> Vec<KeyEvent> {
        let keys: Vec<(u16, u16)> = {
            let mut guard = self.pressed_keys.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_empty() {
                return Vec::new();
            }
            let drained: Vec<(u16, u16)> = guard.iter().copied().collect();
            guard.clear();
            drained
        };
        let events: Vec<KeyEvent> = keys
            .into_iter()
            .map(|(scancode, vk)| KeyEvent {
                scancode,
                vk,
                pressed: false,
                modifiers: 0,
            })
            .collect();
        if !self.dry_run {
            #[cfg(windows)]
            {
                let route_via_service = should_route_via_service_locked()
                    || system_ops::is_foreground_window_elevated();
                for &ev in &events {
                    if route_via_service {
                        let req = ServiceRequest::KeyEvent {
                            scancode: ev.scancode,
                            vk: ev.vk,
                            pressed: false,
                        };
                        if system_ops::forward_service_input(&req).is_ok() {
                            continue;
                        }
                    }
                    let _ = win_impl::send_key(ev, &self.blocked_inputs);
                }
            }
        }
        events
    }

    pub fn blocked_input_count(&self) -> u64 {
        self.blocked_inputs.load(Ordering::Acquire)
    }

    pub fn handle_mouse_move_rel(&self, ev: MouseMoveRel) -> Result<(), HostError> {
        if self.dry_run {
            return Ok(());
        }
        #[cfg(windows)]
        {
            let mut tried_service = false;
            if should_route_pointer_via_service(
                should_route_via_service_locked(),
                system_ops::is_pointer_target_elevated(None),
                false,
            ) {
                tried_service = true;
                if system_ops::forward_service_input(&ServiceRequest::MouseMoveRel {
                    dx: ev.dx,
                    dy: ev.dy,
                })
                .is_ok()
                {
                    return Ok(());
                }
            }
            if !win_impl::send_mouse_rel(ev.dx, ev.dy, &self.blocked_inputs)? && !tried_service {
                let _ = system_ops::forward_service_input(&ServiceRequest::MouseMoveRel {
                    dx: ev.dx,
                    dy: ev.dy,
                });
            }
        }
        #[cfg(not(windows))]
        let _ = ev;
        Ok(())
    }

    pub fn handle_mouse_move_abs(&self, ev: MouseMoveAbs) -> Result<(), HostError> {
        if self.dry_run {
            return Ok(());
        }
        #[cfg(windows)]
        {
            let bounds = *self
                .capture_bounds
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let (px, py) = bounds.normalized_to_pixel(ev.x, ev.y);
            let mut tried_service = false;
            if should_route_pointer_via_service(
                should_route_via_service_locked(),
                system_ops::is_pointer_target_elevated(None),
                system_ops::is_pointer_target_elevated(Some((px, py))),
            ) {
                tried_service = true;
                let (vx, vy, vw, vh) = cached_virtual_screen_rect(bounds);
                let (vdx, vdy) =
                    bounds.normalized_to_virtual_desktop_abs(ev.x, ev.y, vx, vy, vw, vh);
                if system_ops::forward_service_input(&ServiceRequest::MouseMoveAbs { vdx, vdy })
                    .is_ok()
                {
                    return Ok(());
                }
            }
            if !win_impl::send_mouse_abs(ev.x, ev.y, bounds, &self.blocked_inputs)?
                && !tried_service
            {
                let (vx, vy, vw, vh) = cached_virtual_screen_rect(bounds);
                let (vdx, vdy) =
                    bounds.normalized_to_virtual_desktop_abs(ev.x, ev.y, vx, vy, vw, vh);
                let _ =
                    system_ops::forward_service_input(&ServiceRequest::MouseMoveAbs { vdx, vdy });
            }
        }
        #[cfg(not(windows))]
        let _ = ev;
        Ok(())
    }

    pub fn handle_mouse_button(&self, ev: MouseButtonEvent) -> Result<(), HostError> {
        let bit = mouse_button_bit(ev.button);
        if ev.pressed {
            self.pressed_buttons.fetch_or(bit, Ordering::AcqRel);
        } else {
            self.pressed_buttons.fetch_and(!bit, Ordering::AcqRel);
        }
        if self.dry_run {
            return Ok(());
        }
        #[cfg(windows)]
        {
            let mut tried_service = false;
            if should_route_via_service_locked() || system_ops::is_pointer_target_elevated(None) {
                tried_service = true;
                let req = ServiceRequest::MouseButton {
                    button: ev.button as u8,
                    pressed: ev.pressed,
                };
                if system_ops::forward_service_input(&req).is_ok() {
                    return Ok(());
                }
                if ev.pressed {
                    self.blocked_inputs.fetch_add(1, Ordering::AcqRel);
                    self.uipi_blocked_seq.fetch_add(1, Ordering::AcqRel);
                }
            }
            if !win_impl::send_mouse_button(ev.button, ev.pressed, &self.blocked_inputs)? {
                let req = ServiceRequest::MouseButton {
                    button: ev.button as u8,
                    pressed: ev.pressed,
                };
                if !tried_service && system_ops::forward_service_input(&req).is_ok() {
                    return Ok(());
                }
                if ev.pressed {
                    self.uipi_blocked_seq.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        #[cfg(not(windows))]
        let _ = ev;
        Ok(())
    }

    pub fn handle_mouse_wheel(&self, ev: MouseWheel) -> Result<(), HostError> {
        if self.dry_run {
            return Ok(());
        }
        #[cfg(windows)]
        {
            let mut tried_service = false;
            if should_route_via_service_locked() || system_ops::is_pointer_target_elevated(None) {
                tried_service = true;
                if system_ops::forward_service_input(&ServiceRequest::MouseWheel {
                    dx: ev.dx,
                    dy: ev.dy,
                })
                .is_ok()
                {
                    return Ok(());
                }
                self.blocked_inputs.fetch_add(1, Ordering::AcqRel);
                self.uipi_blocked_seq.fetch_add(1, Ordering::AcqRel);
            }
            if !win_impl::send_mouse_wheel(ev.dx, ev.dy, &self.blocked_inputs)? {
                if !tried_service
                    && system_ops::forward_service_input(&ServiceRequest::MouseWheel {
                        dx: ev.dx,
                        dy: ev.dy,
                    })
                    .is_ok()
                {
                    return Ok(());
                }
                self.uipi_blocked_seq.fetch_add(1, Ordering::AcqRel);
            }
        }
        #[cfg(not(windows))]
        let _ = ev;
        Ok(())
    }

    pub fn handle_key_event(&self, ev: KeyEvent) -> Result<(), HostError> {
        if let Some(key_id) = normalize_key_id(ev.scancode, ev.vk) {
            let mut guard = self.pressed_keys.lock().unwrap_or_else(|e| e.into_inner());
            if ev.pressed {
                guard.insert(key_id);
            } else {
                guard.remove(&key_id);
                // If key-up arrived as a generic modifier VK with no scancode, clear the
                // corresponding right-hand modifier scancode as well so neither side sticks.
                if ev.scancode == 0 {
                    match ev.vk {
                        0x10 => {
                            guard.remove(&(0x0036, 0));
                        }
                        0x11 => {
                            guard.remove(&(0xE01D, 0));
                        }
                        0x12 => {
                            guard.remove(&(0xE038, 0));
                        }
                        _ => {}
                    }
                }
            }
        }
        if self.dry_run {
            return Ok(());
        }
        #[cfg(windows)]
        {
            let mut tried_service = false;
            if should_route_via_service_locked() || system_ops::is_foreground_window_elevated() {
                tried_service = true;
                let req = ServiceRequest::KeyEvent {
                    scancode: ev.scancode,
                    vk: ev.vk,
                    pressed: ev.pressed,
                };
                if system_ops::forward_service_input(&req).is_ok() {
                    return Ok(());
                }
                if ev.pressed {
                    self.blocked_inputs.fetch_add(1, Ordering::AcqRel);
                    self.uipi_blocked_seq.fetch_add(1, Ordering::AcqRel);
                }
            }
            if !win_impl::send_key(ev, &self.blocked_inputs)? {
                let req = ServiceRequest::KeyEvent {
                    scancode: ev.scancode,
                    vk: ev.vk,
                    pressed: ev.pressed,
                };
                if !tried_service && system_ops::forward_service_input(&req).is_ok() {
                    return Ok(());
                }
                if ev.pressed {
                    self.uipi_blocked_seq.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        #[cfg(not(windows))]
        let _ = ev;
        Ok(())
    }
}

/// Returns `true` when pointer injection should be forwarded through the elevated
/// `RelayDesktopService` pipe (session locked with pipe ready, or current/destination
/// window running at a higher integrity level under UIPI).
#[cfg(any(windows, test))]
pub(crate) fn should_route_pointer_via_service(
    locked_ready: bool,
    current_elevated: bool,
    dest_elevated: bool,
) -> bool {
    locked_ready || current_elevated || dest_elevated
}

#[cfg(windows)]
fn should_route_via_service_locked() -> bool {
    system_ops::is_session_locked() && system_ops::cached_service_status().pipe_ready
}

/// Computes `(make_code, is_extended)` from a wire scancode (`0xE0xx` / `0xE1xx` prefix).
pub fn split_extended_scancode(scancode: u16) -> (u16, bool) {
    let hi = scancode & 0xFF00;
    let is_ext = hi == 0xE000 || hi == 0xE100;
    (scancode & 0x00FF, is_ext)
}

/// Maps common Win32 virtual-key codes to their canonical US Set-1 scancode (with `0xE000`
/// extended prefix where applicable) so mixed scancode/VK down/up events share one key identity.
pub fn vk_to_canonical_scancode(vk: u16) -> Option<u16> {
    let sc = match vk {
        // Letters A-Z
        0x41 => 0x001E,
        0x42 => 0x0030,
        0x43 => 0x002E,
        0x44 => 0x0020,
        0x45 => 0x0012,
        0x46 => 0x0021,
        0x47 => 0x0022,
        0x48 => 0x0023,
        0x49 => 0x0017,
        0x4A => 0x0024,
        0x4B => 0x0025,
        0x4C => 0x0026,
        0x4D => 0x0032,
        0x4E => 0x0031,
        0x4F => 0x0018,
        0x50 => 0x0019,
        0x51 => 0x0010,
        0x52 => 0x0013,
        0x53 => 0x001F,
        0x54 => 0x0014,
        0x55 => 0x0016,
        0x56 => 0x002F,
        0x57 => 0x0011,
        0x58 => 0x002D,
        0x59 => 0x0015,
        0x5A => 0x002C,
        // Top-row digits 0-9
        0x30 => 0x000B,
        0x31 => 0x0002,
        0x32 => 0x0003,
        0x33 => 0x0004,
        0x34 => 0x0005,
        0x35 => 0x0006,
        0x36 => 0x0007,
        0x37 => 0x0008,
        0x38 => 0x0009,
        0x39 => 0x000A,
        // Function keys F1-F12
        0x70 => 0x003B,
        0x71 => 0x003C,
        0x72 => 0x003D,
        0x73 => 0x003E,
        0x74 => 0x003F,
        0x75 => 0x0040,
        0x76 => 0x0041,
        0x77 => 0x0042,
        0x78 => 0x0043,
        0x79 => 0x0044,
        0x7A => 0x0057,
        0x7B => 0x0058,
        // Control & editing
        0x08 => 0x000E, // Backspace
        0x09 => 0x000F, // Tab
        0x0D => 0x001C, // Enter
        0x14 => 0x003A, // CapsLock
        0x1B => 0x0001, // Escape
        0x20 => 0x0039, // Space
        0x21 => 0xE049, // PageUp
        0x22 => 0xE051, // PageDown
        0x23 => 0xE04F, // End
        0x24 => 0xE047, // Home
        0x25 => 0xE04B, // Left
        0x26 => 0xE048, // Up
        0x27 => 0xE04D, // Right
        0x28 => 0xE050, // Down
        0x2D => 0xE052, // Insert
        0x2E => 0xE053, // Delete
        0x5B => 0xE05B, // LWin
        0x5C => 0xE05C, // RWin
        0x5D => 0xE05D, // Apps
        0x90 => 0x0045, // NumLock
        0x91 => 0x0046, // ScrollLock
        // Modifiers (generic aliases default to left side)
        0x10 | 0xA0 => 0x002A, // Shift / LShift
        0xA1 => 0x0036,        // RShift
        0x11 | 0xA2 => 0x001D, // Control / LCtrl
        0xA3 => 0xE01D,        // RCtrl
        0x12 | 0xA4 => 0x0038, // Menu / LAlt
        0xA5 => 0xE038,        // RAlt
        // OEM punctuation (US ANSI layout)
        0xBA => 0x0027, // ;
        0xBB => 0x000D, // =
        0xBC => 0x0033, // ,
        0xBD => 0x000C, // -
        0xBE => 0x0034, // .
        0xBF => 0x0035, // /
        0xC0 => 0x0029, // `
        0xDB => 0x001A, // [
        0xDC => 0x002B, // \
        0xDD => 0x001B, // ]
        0xDE => 0x0028, // '
        _ => return None,
    };
    Some(sc)
}

/// Normalizes a wire `(scancode, vk)` pair into the canonical key identity used by `send_key`
/// so extended prefixes (`0xE0xx`/`0xE1xx`), mismatched `vk` values on scancode key-ups, and
/// mixed scancode/VK down/up events always match cleanly when tracking held keys.
pub fn normalize_key_id(scancode: u16, vk: u16) -> Option<(u16, u16)> {
    let (scan, is_ext) = split_extended_scancode(scancode);
    if scan != 0 {
        let hi = scancode & 0xFF00;
        let norm_scan = if hi == 0xE100 {
            0xE100 | scan
        } else if is_ext {
            0xE000 | scan
        } else {
            scan
        };
        Some((norm_scan, 0))
    } else if vk != 0 {
        if let Some(norm_scan) = vk_to_canonical_scancode(vk) {
            Some((norm_scan, 0))
        } else {
            Some((0, vk))
        }
    } else {
        None
    }
}

#[cfg(windows)]
pub(crate) fn sync_thread_desktop() -> bool {
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
        DF_ALLOWOTHERACCOUNTHOOK,
    };
    unsafe {
        // Matches Apollo/Sunshine `syncThreadDesktop()`: attaches the calling worker thread
        // to the active input desktop (handles UAC/secure-desktop transitions and headless threads).
        if let Ok(hdesk) = OpenInputDesktop(
            DF_ALLOWOTHERACCOUNTHOOK,
            false,
            DESKTOP_ACCESS_FLAGS(0x01FF),
        ) {
            let ok = SetThreadDesktop(hdesk).is_ok();
            let _ = CloseDesktop(hdesk);
            return ok;
        }
        false
    }
}

#[cfg(windows)]
mod win_impl {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
        MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
        MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
        MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    };

    use super::*;

    const XBUTTON1: u32 = 0x0001;
    const XBUTTON2: u32 = 0x0002;

    fn send_inputs(inputs: &[INPUT], blocked_counter: &AtomicU64) -> Result<bool, HostError> {
        if inputs.is_empty() {
            return Ok(true);
        }
        let mut sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 && sync_thread_desktop() {
            sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        }
        if sent == 0 {
            let count = blocked_counter.fetch_add(1, Ordering::AcqRel) + 1;
            let err = std::io::Error::last_os_error();
            if count == 1 || count.is_multiple_of(32) {
                tracing::warn!(
                    %err,
                    blocked_total = count,
                    elevated = is_process_elevated(),
                    "SendInput blocked (likely Windows UIPI: target window has higher integrity/UIAccess)"
                );
            }
            return Ok(false);
        }
        Ok(true)
    }

    pub fn send_mouse_rel(dx: i32, dy: i32, blocked: &AtomicU64) -> Result<bool, HostError> {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send_inputs(&[input], blocked)
    }

    pub fn send_mouse_abs(
        x: u16,
        y: u16,
        bounds: CaptureBounds,
        blocked: &AtomicU64,
    ) -> Result<bool, HostError> {
        let (vx, vy, vw, vh) = cached_virtual_screen_rect(bounds);
        let (vdx, vdy) = bounds.normalized_to_virtual_desktop_abs(x, y, vx, vy, vw, vh);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: vdx,
                    dy: vdy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send_inputs(&[input], blocked)
    }

    pub fn send_mouse_button(
        button: MouseButton,
        pressed: bool,
        blocked: &AtomicU64,
    ) -> Result<bool, HostError> {
        let (flags, data): (MOUSE_EVENT_FLAGS, u32) = match (button, pressed) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
            (MouseButton::X1, false) => (MOUSEEVENTF_XUP, XBUTTON1),
            (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
            (MouseButton::X2, false) => (MOUSEEVENTF_XUP, XBUTTON2),
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send_inputs(&[input], blocked)
    }

    pub fn send_mouse_wheel(dx: i16, dy: i16, blocked: &AtomicU64) -> Result<bool, HostError> {
        let mut inputs = Vec::with_capacity(2);
        if dy != 0 {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dy as i32) as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if dx != 0 {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dx as i32) as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        send_inputs(&inputs, blocked)
    }

    pub fn send_key(ev: KeyEvent, blocked: &AtomicU64) -> Result<bool, HostError> {
        let (scan, is_ext) = split_extended_scancode(ev.scancode);
        let mut flags: KEYBD_EVENT_FLAGS = if scan != 0 {
            KEYEVENTF_SCANCODE
        } else {
            KEYBD_EVENT_FLAGS(0)
        };
        if is_ext {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !ev.pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: if scan != 0 {
                        VIRTUAL_KEY(0)
                    } else {
                        VIRTUAL_KEY(ev.vk)
                    },
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send_inputs(&[input], blocked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scancode_extended_bit_splits_e0_and_e1_prefixes() {
        assert_eq!(split_extended_scancode(0xE048), (0x48, true));
        assert_eq!(split_extended_scancode(0xE11D), (0x1D, true));
        assert_eq!(split_extended_scancode(0x001E), (0x1E, false));
    }

    #[test]
    fn pointer_service_routing_covers_lock_and_uipi_targets() {
        assert!(!should_route_pointer_via_service(false, false, false));
        assert!(should_route_pointer_via_service(true, false, false));
        assert!(should_route_pointer_via_service(false, true, false));
        assert!(should_route_pointer_via_service(false, false, true));
        assert!(should_route_pointer_via_service(true, true, true));
    }

    #[test]
    fn normalize_key_id_matches_mixed_scancode_and_vk_events() {
        assert_eq!(normalize_key_id(0, 0), None);
        assert_eq!(normalize_key_id(0x001E, 0x41), normalize_key_id(0, 0x41));
        assert_eq!(normalize_key_id(0x001E, 0), normalize_key_id(0, 0x41));
        assert_eq!(normalize_key_id(0xE048, 0x26), normalize_key_id(0, 0x26));
        assert_eq!(normalize_key_id(0xE053, 0x2E), normalize_key_id(0, 0x2E));
        assert_eq!(normalize_key_id(0x0036, 0xA1), normalize_key_id(0, 0xA1));
        assert_eq!(normalize_key_id(0xE11D, 0), Some((0xE11D, 0)));
        assert_eq!(normalize_key_id(0, 0x007C), Some((0, 0x007C)));

        let h = MouseKeyHandler::new(true);
        // Scancode down followed by VK-only up releases cleanly.
        h.handle_key_event(KeyEvent {
            scancode: 0x001E,
            vk: 0x41,
            pressed: true,
            modifiers: 0,
        })
        .unwrap();
        assert_eq!(h.pressed_keys_count(), 1);
        h.handle_key_event(KeyEvent {
            scancode: 0,
            vk: 0x41,
            pressed: false,
            modifiers: 0,
        })
        .unwrap();
        assert_eq!(h.pressed_keys_count(), 0);

        // VK-only down followed by scancode-only up releases cleanly.
        h.handle_key_event(KeyEvent {
            scancode: 0,
            vk: 0x26,
            pressed: true,
            modifiers: 0,
        })
        .unwrap();
        assert_eq!(h.pressed_keys_count(), 1);
        h.handle_key_event(KeyEvent {
            scancode: 0xE048,
            vk: 0,
            pressed: false,
            modifiers: 0,
        })
        .unwrap();
        assert_eq!(h.pressed_keys_count(), 0);

        // Right-Shift down released by generic VK_SHIFT clears cleanly.
        h.handle_key_event(KeyEvent {
            scancode: 0x0036,
            vk: 0xA1,
            pressed: true,
            modifiers: 0,
        })
        .unwrap();
        assert_eq!(h.pressed_keys_count(), 1);
        h.handle_key_event(KeyEvent {
            scancode: 0,
            vk: 0x10,
            pressed: false,
            modifiers: 0,
        })
        .unwrap();
        assert_eq!(h.pressed_keys_count(), 0);
    }
}
