use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

use core_proto::frame::MAX_TOUCH_POINTS;
use core_proto::{TouchEvent, TouchPhase};

use crate::capture::CaptureBounds;
use crate::error::HostError;
use crate::system_ops::{self, ServiceRequest};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedTouchAction {
    Down,
    Update,
    Up,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTouchContact {
    pub id: u32,
    pub px: i32,
    pub py: i32,
    pub action: ResolvedTouchAction,
}

/// Host-side Windows touch contact state machine modeled directly after Apollo / Sunshine's
/// `src/platform/windows/input.cpp` (`InjectSyntheticPointerInput` / `InjectTouchInput`).
///
/// Key Windows 10/11 invariants enforced:
/// 1. Every injection call must pass a contiguous slice containing ALL currently active contacts.
/// 2. **NEVER** set `POINTER_FLAG_PRIMARY`: Windows assigns primary internally and rejects
///    caller-supplied `POINTER_FLAG_PRIMARY` with `ERROR_INVALID_PARAMETER (0x80070057)`.
/// 3. On `UP` / `CANCEL`, preserve the **exact last `(px, py)`** from `DOWN`/`MOVE` and clear
///    `touchMask`, `pressure`, and `rcContact` (altering coordinates or setting contact masks on
///    `UP` causes `ERROR_INVALID_PARAMETER` on Windows 11).
/// 4. While fingers remain stationary in contact, call `refresh_batch()` every ~40–50ms
///    (matching Apollo's `ISPI_REPEAT_INTERVAL = 50ms`) so Windows does not auto-cancel active
///    contacts after ~1 second — enabling native Windows press-and-hold right-click & dragging.
#[derive(Debug, Default)]
pub struct TouchContactTracker {
    active_contacts: BTreeMap<u32, (i32, i32)>,
}

impl TouchContactTracker {
    pub fn reset(&mut self) {
        self.active_contacts.clear();
    }

    pub fn active_count(&self) -> usize {
        self.active_contacts.len()
    }

    /// Resolves an incoming `TouchEvent` against `bounds` and active contact state, producing
    /// a strictly valid full-frame contact slice ready for Windows pointer/touch injection.
    pub fn prepare_batch(
        &mut self,
        ev: &TouchEvent,
        bounds: CaptureBounds,
    ) -> Vec<ResolvedTouchContact> {
        let mut frame_actions: BTreeMap<u32, (i32, i32, ResolvedTouchAction)> = BTreeMap::new();

        for pt in &ev.points {
            let (px, py) = bounds.normalized_to_pixel(pt.x, pt.y);
            match pt.phase {
                TouchPhase::Down => {
                    if self.active_contacts.contains_key(&pt.id) {
                        frame_actions.insert(pt.id, (px, py, ResolvedTouchAction::Update));
                    } else if self.active_contacts.len() + count_new_downs(&frame_actions)
                        < MAX_TOUCH_POINTS
                    {
                        frame_actions.insert(pt.id, (px, py, ResolvedTouchAction::Down));
                    }
                }
                TouchPhase::Move => {
                    if self.active_contacts.contains_key(&pt.id) {
                        frame_actions.insert(pt.id, (px, py, ResolvedTouchAction::Update));
                    } else if self.active_contacts.len() + count_new_downs(&frame_actions)
                        < MAX_TOUCH_POINTS
                    {
                        frame_actions.insert(pt.id, (px, py, ResolvedTouchAction::Down));
                    }
                }
                TouchPhase::Up => {
                    // Windows 11 requires UP to keep exact last active coordinates!
                    if let Some(&(last_px, last_py)) = self.active_contacts.get(&pt.id) {
                        frame_actions.insert(pt.id, (last_px, last_py, ResolvedTouchAction::Up));
                    }
                }
                TouchPhase::Cancel => {
                    if let Some(&(last_px, last_py)) = self.active_contacts.get(&pt.id) {
                        frame_actions
                            .insert(pt.id, (last_px, last_py, ResolvedTouchAction::Cancel));
                    }
                }
            }
        }

        // Include every other currently active contact as UPDATE at its last known pixel position.
        for (&id, &(px, py)) in &self.active_contacts {
            frame_actions
                .entry(id)
                .or_insert((px, py, ResolvedTouchAction::Update));
        }

        let mut batch = Vec::with_capacity(frame_actions.len().min(MAX_TOUCH_POINTS));
        for (&id, &(px, py, action)) in frame_actions.iter().take(MAX_TOUCH_POINTS) {
            batch.push(ResolvedTouchContact { id, px, py, action });
            match action {
                ResolvedTouchAction::Down | ResolvedTouchAction::Update => {
                    self.active_contacts.insert(id, (px, py));
                }
                ResolvedTouchAction::Up | ResolvedTouchAction::Cancel => {
                    self.active_contacts.remove(&id);
                }
            }
        }
        batch
    }

    /// Generates an `UPDATE` keepalive frame for all active contacts (called every ~40–50ms
    /// so Windows does not time out stationary touches during press-and-hold right-click).
    pub fn refresh_batch(&self) -> Vec<ResolvedTouchContact> {
        self.active_contacts
            .iter()
            .take(MAX_TOUCH_POINTS)
            .map(|(&id, &(px, py))| ResolvedTouchContact {
                id,
                px,
                py,
                action: ResolvedTouchAction::Update,
            })
            .collect()
    }

    /// Generates CANCEL contacts for every currently active finger (used on disconnect/reset).
    pub fn cancel_all(&mut self) -> Vec<ResolvedTouchContact> {
        if self.active_contacts.is_empty() {
            return Vec::new();
        }
        let batch = self
            .active_contacts
            .iter()
            .take(MAX_TOUCH_POINTS)
            .map(|(&id, &(px, py))| ResolvedTouchContact {
                id,
                px,
                py,
                action: ResolvedTouchAction::Cancel,
            })
            .collect();
        self.reset();
        batch
    }
}

fn count_new_downs(map: &BTreeMap<u32, (i32, i32, ResolvedTouchAction)>) -> usize {
    map.values()
        .filter(|(_, _, action)| *action == ResolvedTouchAction::Down)
        .count()
}

pub struct TouchHandler {
    dry_run: bool,
    injection_unavailable: bool,
    error_count: u64,
    uipi_blocked_seq: Arc<AtomicU32>,
    capture_bounds: Arc<RwLock<CaptureBounds>>,
    tracker: TouchContactTracker,
    #[cfg(windows)]
    backend: Option<win_impl::WinTouchBackend>,
}

impl TouchHandler {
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
            injection_unavailable: false,
            error_count: 0,
            uipi_blocked_seq,
            capture_bounds,
            tracker: TouchContactTracker::default(),
            #[cfg(windows)]
            backend: None,
        }
    }

    pub fn error_count(&self) -> u64 {
        self.error_count
    }

    pub fn active_count(&self) -> usize {
        self.tracker.active_count()
    }

    pub fn reset_contacts(&mut self) {
        let cancel_batch = self.tracker.cancel_all();
        if self.dry_run || self.injection_unavailable || cancel_batch.is_empty() {
            return;
        }
        #[cfg(windows)]
        {
            if let Some(ref mut backend) = self.backend {
                let _ = backend.inject_batch(&cancel_batch);
            }
        }
    }

    /// Refreshes active stationary touch contacts to prevent Windows' ~1s synthetic touch timeout
    /// (enables native Windows touch press-and-hold right-click and long drags).
    pub fn refresh_active_contacts(&mut self) {
        if self.dry_run || self.injection_unavailable || self.tracker.active_count() == 0 {
            return;
        }
        let batch = self.tracker.refresh_batch();
        if batch.is_empty() {
            return;
        }
        #[cfg(windows)]
        {
            if let Some(ref mut backend) = self.backend {
                if let Err(err) = backend.inject_batch(&batch) {
                    tracing::debug!(%err, "touch keepalive refresh failed; resetting contacts");
                    self.tracker.reset();
                }
            }
        }
    }

    pub fn handle_touch_event(&mut self, ev: &TouchEvent) -> Result<(), HostError> {
        ev.validate()?;
        if ev.points.len() > MAX_TOUCH_POINTS {
            return Err(HostError::Control(format!(
                "touch point count {} exceeds {MAX_TOUCH_POINTS}",
                ev.points.len()
            )));
        }
        let bounds = *self.capture_bounds.read().unwrap();
        let batch = self.tracker.prepare_batch(ev, bounds);
        if self.dry_run || self.injection_unavailable || batch.is_empty() {
            return Ok(());
        }

        #[cfg(windows)]
        {
            // When single-finger tapping an elevated (`HIGH_ADMIN`) window like Task Manager,
            // route a crisp click through `RelayDesktopService` (if enabled) so UIPI doesn't
            // silently swallow the tap; otherwise surface a UIPI hint back to Android.
            if batch.len() == 1 {
                let pt = batch[0];
                if system_ops::is_target_window_elevated(Some((pt.px, pt.py))) {
                    if pt.action == ResolvedTouchAction::Up {
                        let (vdx, vdy) = win_impl::pixel_to_vdesk_abs(pt.px, pt.py);
                        if system_ops::forward_service_input(&ServiceRequest::ClickAbs {
                            vdx,
                            vdy,
                            button: 0,
                        })
                        .is_ok()
                        {
                            return Ok(());
                        }
                        self.error_count = self.error_count.saturating_add(1);
                        self.uipi_blocked_seq.fetch_add(1, Ordering::AcqRel);
                    } else if pt.action == ResolvedTouchAction::Down
                        && system_ops::ping_service()
                    {
                        return Ok(());
                    }
                }
            }
            if self.backend.is_none() {
                match win_impl::WinTouchBackend::init() {
                    Ok(b) => {
                        tracing::info!(backend = b.name(), "Windows native touch backend initialized");
                        self.backend = Some(b);
                    }
                    Err(err) => {
                        tracing::warn!(%err, "Windows touch injection unavailable in current session");
                        self.injection_unavailable = true;
                        return Ok(());
                    }
                }
            }

            if let Some(ref mut backend) = self.backend {
                if let Err(err) = backend.inject_batch(&batch) {
                    self.error_count = self.error_count.saturating_add(1);
                    if self.error_count == 1 || self.error_count.is_multiple_of(32) {
                        tracing::warn!(
                            %err,
                            backend = backend.name(),
                            errors = self.error_count,
                            contacts = batch.len(),
                            "Windows touch injection failed; resetting touch state"
                        );
                    }
                    self.tracker.reset();
                    // Re-create backend cleanly on next touch (handles UAC/desktop switch).
                    self.backend = None;
                }
            }
        }

        Ok(())
    }
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::c_void;

    use windows::core::{s, BOOL};
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows::Win32::UI::Input::Pointer::{
        InitializeTouchInjection, InjectTouchInput, POINTER_FLAGS, POINTER_FLAG_CANCELED,
        POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE, POINTER_FLAG_UP,
        POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_TOUCH_INFO, TOUCH_FEEDBACK_DEFAULT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, PT_TOUCH, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, TOUCH_MASK_CONTACTAREA,
        TOUCH_MASK_PRESSURE,
    };

    use super::*;
    use crate::control::mouse_key::sync_thread_desktop;

    /// Fingertip contact half-size in physical pixels (8x8 px precision box for window close buttons).
    const CONTACT_RADIUS_PX: i32 = 4;
    const POINTER_FEEDBACK_DEFAULT_MODE: u32 = 1;

    pub(super) fn pixel_to_vdesk_abs(px: i32, py: i32) -> (i32, i32) {
        use windows::Win32::UI::WindowsAndMessaging::{
            SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        };
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            CaptureBounds::pixel_to_virtual_desktop_abs(px, py, vx, vy, vw, vh)
        }
    }

    /// Exact ABI layout of Win32 `POINTER_TYPE_INFO` (`sizeof == 152` on x86_64) for `PT_TOUCH`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct PointerTypeInfo {
        r#type: i32,
        touch_info: POINTER_TOUCH_INFO,
    }

    pub(super) type FnCreateSyntheticPointerDevice =
        unsafe extern "system" fn(i32, u32, u32) -> *mut c_void;
    pub(super) type FnInjectSyntheticPointerInput =
        unsafe extern "system" fn(*mut c_void, *const PointerTypeInfo, u32) -> BOOL;
    pub(super) type FnDestroySyntheticPointerDevice = unsafe extern "system" fn(*mut c_void);

    pub(super) enum WinTouchBackend {
        SyntheticPointer {
            device: *mut c_void,
            inject: FnInjectSyntheticPointerInput,
            destroy: FnDestroySyntheticPointerDevice,
        },
        LegacyTouchInjection,
    }

    // SAFETY: The opaque `HSYNTHETICPOINTERDEVICE` handle is created/destroyed under `TouchHandler`
    // mutex protection; Win32 pointer injection APIs accept the handle from any desktop-synced thread.
    unsafe impl Send for WinTouchBackend {}

    impl Drop for WinTouchBackend {
        fn drop(&mut self) {
            if let Self::SyntheticPointer {
                device, destroy, ..
            } = self
            {
                if !device.is_null() {
                    unsafe { destroy(*device) };
                    *device = std::ptr::null_mut();
                }
            }
        }
    }

    impl WinTouchBackend {
        pub fn name(&self) -> &'static str {
            match self {
                Self::SyntheticPointer { .. } => "SyntheticPointerDevice(Win10/11)",
                Self::LegacyTouchInjection => "InjectTouchInput(Legacy)",
            }
        }

        pub fn init() -> Result<Self, HostError> {
            let _ = sync_thread_desktop();
            // Prefer Apollo/Sunshine's modern Win10 1809+ / Win11 CreateSyntheticPointerDevice API.
            if let Ok(synth) = Self::init_synthetic() {
                return Ok(synth);
            }
            unsafe {
                InitializeTouchInjection(MAX_TOUCH_POINTS as u32, TOUCH_FEEDBACK_DEFAULT)
                    .map_err(|e| HostError::Control(format!("InitializeTouchInjection failed: {e}")))?;
            }
            Ok(Self::LegacyTouchInjection)
        }

        fn init_synthetic() -> Result<Self, HostError> {
            unsafe {
                let user32 = GetModuleHandleA(s!("user32.dll"))
                    .map_err(|e| HostError::Control(format!("GetModuleHandleA(user32) failed: {e}")))?;
                let p_create = GetProcAddress(user32, s!("CreateSyntheticPointerDevice"))
                    .ok_or_else(|| HostError::Control("CreateSyntheticPointerDevice missing".into()))?;
                let p_inject = GetProcAddress(user32, s!("InjectSyntheticPointerInput"))
                    .ok_or_else(|| HostError::Control("InjectSyntheticPointerInput missing".into()))?;
                let p_destroy = GetProcAddress(user32, s!("DestroySyntheticPointerDevice"))
                    .ok_or_else(|| HostError::Control("DestroySyntheticPointerDevice missing".into()))?;

                let create: FnCreateSyntheticPointerDevice = std::mem::transmute(p_create);
                let inject: FnInjectSyntheticPointerInput = std::mem::transmute(p_inject);
                let destroy: FnDestroySyntheticPointerDevice = std::mem::transmute(p_destroy);

                let device = create(
                    PT_TOUCH.0,
                    MAX_TOUCH_POINTS as u32,
                    POINTER_FEEDBACK_DEFAULT_MODE,
                );
                if device.is_null() {
                    let err = std::io::Error::last_os_error();
                    return Err(HostError::Control(format!(
                        "CreateSyntheticPointerDevice failed: {err}"
                    )));
                }
                Ok(Self::SyntheticPointer {
                    device,
                    inject,
                    destroy,
                })
            }
        }

        pub fn inject_batch(&mut self, batch: &[ResolvedTouchContact]) -> Result<(), HostError> {
            if batch.is_empty() {
                return Ok(());
            }
            match self {
                Self::SyntheticPointer { device, inject, .. } => {
                    // Windows 10/11 InjectSyntheticPointerInput interprets ptPixelLocation/rcContact
                    // as 0-based offsets from the virtual desktop origin (SM_XVIRTUALSCREEN,
                    // SM_YVIRTUALSCREEN), NOT signed desktop coordinates! Subtract (vx, vy) so
                    // multi-monitor layouts with a left/top secondary display never shift touches.
                    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
                    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
                    let items: Vec<PointerTypeInfo> = batch
                        .iter()
                        .map(|pt| {
                            let (sx, sy) =
                                CaptureBounds::pixel_to_synthetic_pointer(pt.px, pt.py, vx, vy);
                            PointerTypeInfo {
                                r#type: PT_TOUCH.0,
                                touch_info: build_touch_info(pt.id, sx, sy, pt.action),
                            }
                        })
                        .collect();
                    let ok = unsafe { inject(*device, items.as_ptr(), items.len() as u32).as_bool() };
                    if ok {
                        return Ok(());
                    }
                    // Retry once after syncing active input desktop (Apollo pattern).
                    if sync_thread_desktop()
                        && unsafe { inject(*device, items.as_ptr(), items.len() as u32).as_bool() }
                    {
                        return Ok(());
                    }
                    let err = std::io::Error::last_os_error();
                    Err(HostError::Control(format!(
                        "InjectSyntheticPointerInput failed: {err}"
                    )))
                }
                Self::LegacyTouchInjection => {
                    let contacts: Vec<POINTER_TOUCH_INFO> = batch
                        .iter()
                        .map(|pt| build_touch_info(pt.id, pt.px, pt.py, pt.action))
                        .collect();
                    if unsafe { InjectTouchInput(&contacts) }.is_ok() {
                        return Ok(());
                    }
                    if sync_thread_desktop() && unsafe { InjectTouchInput(&contacts) }.is_ok() {
                        return Ok(());
                    }
                    unsafe { InjectTouchInput(&contacts) }
                        .map_err(|e| HostError::Control(format!("InjectTouchInput failed: {e}")))
                }
            }
        }
    }

    fn build_touch_info(id: u32, px: i32, py: i32, action: ResolvedTouchAction) -> POINTER_TOUCH_INFO {
        let (flags, in_contact): (POINTER_FLAGS, bool) = match action {
            ResolvedTouchAction::Down => (
                POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                true,
            ),
            ResolvedTouchAction::Update => (
                POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                true,
            ),
            ResolvedTouchAction::Up => (POINTER_FLAG_UP, false),
            ResolvedTouchAction::Cancel => (POINTER_FLAG_UP | POINTER_FLAG_CANCELED, false),
        };
        POINTER_TOUCH_INFO {
            pointerInfo: POINTER_INFO {
                pointerType: PT_TOUCH,
                pointerId: id,
                pointerFlags: flags,
                ptPixelLocation: POINT { x: px, y: py },
                ..Default::default()
            },
            touchFlags: 0,
            touchMask: if in_contact {
                TOUCH_MASK_CONTACTAREA | TOUCH_MASK_PRESSURE
            } else {
                0
            },
            rcContact: if in_contact {
                RECT {
                    left: px - CONTACT_RADIUS_PX,
                    top: py - CONTACT_RADIUS_PX,
                    right: px + CONTACT_RADIUS_PX,
                    bottom: py + CONTACT_RADIUS_PX,
                }
            } else {
                RECT::default()
            },
            orientation: 0,
            pressure: if in_contact { 512 } else { 0 },
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use core_proto::TouchPoint;

    use super::*;

    #[test]
    fn touch_handler_accepts_up_to_10_and_rejects_over_10() {
        let mut h = TouchHandler::new(true);
        let ok_ev = TouchEvent {
            points: (0..10)
                .map(|i| TouchPoint {
                    id: i,
                    phase: TouchPhase::Down,
                    x: i as u16 * 1000,
                    y: 500,
                })
                .collect(),
        };
        assert!(h.handle_touch_event(&ok_ev).is_ok());

        let too_many = TouchEvent {
            points: (0..11)
                .map(|i| TouchPoint {
                    id: i,
                    phase: TouchPhase::Down,
                    x: 0,
                    y: 0,
                })
                .collect(),
        };
        assert!(h.handle_touch_event(&too_many).is_err());
    }

    #[test]
    fn touch_tracker_keeps_all_active_contacts_preserves_up_coords_and_refreshes_keepalive() {
        let mut tracker = TouchContactTracker::default();
        let bounds = CaptureBounds::from_rect(0, 0, 2560, 1600);

        // 1) Finger 0 down at top-left -> DOWN at (0, 0)
        let b1 = tracker.prepare_batch(
            &TouchEvent {
                points: vec![TouchPoint {
                    id: 0,
                    phase: TouchPhase::Down,
                    x: 0,
                    y: 0,
                }],
            },
            bounds,
        );
        assert_eq!(b1.len(), 1);
        assert_eq!(b1[0].px, 0);
        assert_eq!(b1[0].py, 0);
        assert_eq!(b1[0].action, ResolvedTouchAction::Down);

        // 2) Finger 1 down alone -> batch still includes finger 0 as UPDATE
        let b2 = tracker.prepare_batch(
            &TouchEvent {
                points: vec![TouchPoint {
                    id: 1,
                    phase: TouchPhase::Down,
                    x: 65535,
                    y: 65535,
                }],
            },
            bounds,
        );
        assert_eq!(b2.len(), 2);
        assert_eq!(b2[0].id, 0);
        assert_eq!(b2[0].action, ResolvedTouchAction::Update);
        assert_eq!(b2[1].id, 1);
        assert_eq!(b2[1].px, 2559);
        assert_eq!(b2[1].py, 1599);
        assert_eq!(b2[1].action, ResolvedTouchAction::Down);

        // 3) Keepalive refresh keeps both active contacts alive as UPDATE
        let keep = tracker.refresh_batch();
        assert_eq!(keep.len(), 2);
        assert!(keep.iter().all(|c| c.action == ResolvedTouchAction::Update));

        // 4) Duplicate DOWN degrades safely to UPDATE
        let b3 = tracker.prepare_batch(
            &TouchEvent {
                points: vec![TouchPoint {
                    id: 0,
                    phase: TouchPhase::Down,
                    x: 32768,
                    y: 32768,
                }],
            },
            bounds,
        );
        assert_eq!(b3[0].action, ResolvedTouchAction::Update);
        assert_eq!(b3[0].px, 1280);
        assert_eq!(b3[0].py, 800);

        // 5) Lift with shifted coordinates MUST preserve exact last active coords (Windows 11 rule!)
        let b4 = tracker.prepare_batch(
            &TouchEvent {
                points: vec![
                    TouchPoint {
                        id: 0,
                        phase: TouchPhase::Up,
                        x: 40000,
                        y: 40000,
                    },
                    TouchPoint {
                        id: 1,
                        phase: TouchPhase::Up,
                        x: 1000,
                        y: 1000,
                    },
                ],
            },
            bounds,
        );
        assert_eq!(b4.len(), 2);
        assert_eq!(b4[0].action, ResolvedTouchAction::Up);
        assert_eq!((b4[0].px, b4[0].py), (1280, 800));
        assert_eq!(b4[1].action, ResolvedTouchAction::Up);
        assert_eq!((b4[1].px, b4[1].py), (2559, 1599));
        assert_eq!(tracker.active_count(), 0);
    }

    #[test]
    fn touch_tracker_maps_negative_offset_secondary_monitors_accurately() {
        let mut tracker = TouchContactTracker::default();
        let left_sec = CaptureBounds::from_rect(-1920, 0, 0, 1080);
        let b = tracker.prepare_batch(
            &TouchEvent {
                points: vec![
                    TouchPoint { id: 0, phase: TouchPhase::Down, x: 0, y: 0 },
                    TouchPoint { id: 1, phase: TouchPhase::Down, x: 32768, y: 32768 },
                    TouchPoint { id: 2, phase: TouchPhase::Down, x: 65535, y: 65535 },
                ],
            },
            left_sec,
        );
        assert_eq!((b[0].px, b[0].py), (-1920, 0));
        assert_eq!((b[1].px, b[1].py), (-960, 540));
        assert_eq!((b[2].px, b[2].py), (-1, 1079));
        assert_eq!(CaptureBounds::pixel_to_synthetic_pointer(b[0].px, b[0].py, -1920, 0), (0, 0));
        assert_eq!(CaptureBounds::pixel_to_synthetic_pointer(b[1].px, b[1].py, -1920, 0), (960, 540));
        assert_eq!(CaptureBounds::pixel_to_synthetic_pointer(b[2].px, b[2].py, -1920, 0), (1919, 1079));

        let canceled = tracker.cancel_all();
        assert_eq!(canceled.len(), 3);
        assert!(canceled.iter().all(|c| c.action == ResolvedTouchAction::Cancel));
        assert_eq!(tracker.active_count(), 0);

        let top_left_sec = CaptureBounds::from_rect(-1920, -1080, 0, 0);
        let b2 = tracker.prepare_batch(
            &TouchEvent {
                points: vec![TouchPoint { id: 0, phase: TouchPhase::Down, x: 32768, y: 32768 }],
            },
            top_left_sec,
        );
        assert_eq!((b2[0].px, b2[0].py), (-960, -540));
        assert_eq!(
            CaptureBounds::pixel_to_synthetic_pointer(b2[0].px, b2[0].py, -1920, -1080),
            (960, 540)
        );
    }
}
