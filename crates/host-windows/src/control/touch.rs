use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use core_proto::frame::MAX_TOUCH_POINTS;
use core_proto::{TouchEvent, TouchPhase};

use crate::capture::CaptureBounds;
use crate::error::HostError;
use crate::system_ops::{self, ServiceRequest};

const TOUCH_INIT_BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const TOUCH_INIT_BACKOFF_MAX: Duration = Duration::from_secs(15);
const ELEVATED_TOUCH_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
pub(crate) struct ElevatedTouchEntry {
    x: u16,
    y: u16,
    updated_at: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct InitRetryBackoff {
    next_retry_at: Option<Instant>,
    consecutive_failures: u32,
}

impl InitRetryBackoff {
    pub fn can_attempt(&self, now: Instant) -> bool {
        self.next_retry_at.is_none_or(|t| now >= t)
    }

    pub fn record_failure(&mut self, now: Instant) {
        let shift = self.consecutive_failures.min(4);
        let delay = (TOUCH_INIT_BACKOFF_INITIAL * (1u32 << shift)).min(TOUCH_INIT_BACKOFF_MAX);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.next_retry_at = Some(now + delay);
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.next_retry_at = None;
    }

    #[cfg(test)]
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

pub(crate) fn prune_stale_elevated_touches(
    map: &mut HashMap<u32, ElevatedTouchEntry>,
    now: Instant,
    ttl: Duration,
) -> usize {
    let before = map.len();
    map.retain(|_, entry| now.saturating_duration_since(entry.updated_at) < ttl);
    before - map.len()
}

fn cancel_fallback_batch(batch: &[ResolvedTouchContact]) -> Vec<ResolvedTouchContact> {
    batch
        .iter()
        .map(|c| ResolvedTouchContact {
            action: ResolvedTouchAction::Cancel,
            ..*c
        })
        .collect()
}

trait TouchBackendOps: Send {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn name(&self) -> &'static str;
    fn inject_batch(&mut self, batch: &[ResolvedTouchContact]) -> Result<(), HostError>;
}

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

trait ElevatedTouchOps: Send + Sync {
    fn is_pointer_elevated(&self, px: i32, py: i32) -> bool;
    fn is_pipe_ready(&self) -> bool;
    fn dispatch_click_abs(&self, vdx: i32, vdy: i32) -> bool;
    fn pixel_to_vdesk_abs(&self, px: i32, py: i32, bounds: CaptureBounds) -> (i32, i32);
}

struct OsElevatedTouchOps;

impl ElevatedTouchOps for OsElevatedTouchOps {
    fn is_pointer_elevated(&self, px: i32, py: i32) -> bool {
        #[cfg(windows)]
        {
            system_ops::is_session_locked() || system_ops::is_pointer_target_elevated(Some((px, py)))
        }
        #[cfg(not(windows))]
        {
            let _ = (px, py);
            false
        }
    }

    fn is_pipe_ready(&self) -> bool {
        system_ops::cached_service_status().pipe_ready
    }

    fn dispatch_click_abs(&self, vdx: i32, vdy: i32) -> bool {
        system_ops::forward_service_input(&ServiceRequest::ClickAbs {
            vdx,
            vdy,
            button: 0,
        })
        .is_ok()
    }

    fn pixel_to_vdesk_abs(&self, px: i32, py: i32, bounds: CaptureBounds) -> (i32, i32) {
        #[cfg(windows)]
        {
            win_impl::pixel_to_vdesk_abs(px, py, bounds)
        }
        #[cfg(not(windows))]
        {
            CaptureBounds::pixel_to_virtual_desktop_abs(
                px,
                py,
                bounds.left,
                bounds.top,
                bounds.width,
                bounds.height,
            )
        }
    }
}

pub struct TouchHandler {
    dry_run: bool,
    init_backoff: InitRetryBackoff,
    error_count: u64,
    uipi_blocked_seq: Arc<AtomicU32>,
    capture_bounds: Arc<RwLock<CaptureBounds>>,
    tracker: TouchContactTracker,
    elevated_touch_ids: HashMap<u32, ElevatedTouchEntry>,
    elevated_ops: Box<dyn ElevatedTouchOps>,
    #[cfg(test)]
    skip_os_backend: bool,
    backend: Option<Box<dyn TouchBackendOps>>,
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
            init_backoff: InitRetryBackoff::default(),
            error_count: 0,
            uipi_blocked_seq,
            capture_bounds,
            tracker: TouchContactTracker::default(),
            elevated_touch_ids: HashMap::new(),
            elevated_ops: Box::new(OsElevatedTouchOps),
            #[cfg(test)]
            skip_os_backend: false,
            backend: None,
        }
    }

    #[cfg(test)]
    fn with_test_elevated_ops(
        capture_bounds: Arc<RwLock<CaptureBounds>>,
        uipi_blocked_seq: Arc<AtomicU32>,
        elevated_ops: Box<dyn ElevatedTouchOps>,
    ) -> Self {
        Self {
            dry_run: false,
            init_backoff: InitRetryBackoff::default(),
            error_count: 0,
            uipi_blocked_seq,
            capture_bounds,
            tracker: TouchContactTracker::default(),
            elevated_touch_ids: HashMap::new(),
            elevated_ops,
            skip_os_backend: true,
            backend: None,
        }
    }

    #[cfg(test)]
    fn with_test_backend_and_ops(
        capture_bounds: Arc<RwLock<CaptureBounds>>,
        uipi_blocked_seq: Arc<AtomicU32>,
        elevated_ops: Box<dyn ElevatedTouchOps>,
        backend: Box<dyn TouchBackendOps>,
    ) -> Self {
        Self {
            dry_run: false,
            init_backoff: InitRetryBackoff::default(),
            error_count: 0,
            uipi_blocked_seq,
            capture_bounds,
            tracker: TouchContactTracker::default(),
            elevated_touch_ids: HashMap::new(),
            elevated_ops,
            skip_os_backend: true,
            backend: Some(backend),
        }
    }

    pub fn error_count(&self) -> u64 {
        self.error_count
    }

    pub fn active_count(&self) -> usize {
        self.tracker.active_count()
    }

    #[cfg(test)]
    fn elevated_active_count(&self) -> usize {
        self.elevated_touch_ids.len()
    }

    pub fn reset_contacts(&mut self) {
        self.elevated_touch_ids.clear();
        let cancel_batch = self.tracker.cancel_all();
        if self.dry_run || cancel_batch.is_empty() {
            return;
        }
        if let Some(ref mut backend) = self.backend {
            let _ = backend.inject_batch(&cancel_batch);
        }
    }

    /// Refreshes active stationary touch contacts to prevent Windows' ~1s synthetic touch timeout
    /// (enables native Windows touch press-and-hold right-click and long drags).
    pub fn refresh_active_contacts(&mut self) {
        prune_stale_elevated_touches(
            &mut self.elevated_touch_ids,
            Instant::now(),
            ELEVATED_TOUCH_TTL,
        );
        if self.dry_run || self.tracker.active_count() == 0 {
            return;
        }
        let batch = self.tracker.refresh_batch();
        if batch.is_empty() {
            return;
        }
        if let Some(ref mut backend) = self.backend {
            if let Err(err) = backend.inject_batch(&batch) {
                tracing::debug!(%err, "touch keepalive refresh failed; resetting contacts");
                self.tracker.reset();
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
        let now = Instant::now();
        prune_stale_elevated_touches(&mut self.elevated_touch_ids, now, ELEVATED_TOUCH_TTL);
        let bounds = *self
            .capture_bounds
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if ev.points.iter().any(|p| p.phase == TouchPhase::Cancel) {
            self.elevated_touch_ids.clear();
        }
        if self.dry_run {
            let _ = self.tracker.prepare_batch(ev, bounds);
            return Ok(());
        }

        // Intercept touches targeting elevated windows BEFORE `prepare_batch` inserts them into
        // `tracker.active_contacts`. That way keepalive ticks and micro-jitter moves never hit
        // `InjectSyntheticPointerInput` without an initial DOWN (avoiding tracker resets!).
        let mut tracker_points = Vec::with_capacity(ev.points.len());
        for &pt in &ev.points {
            match pt.phase {
                TouchPhase::Down => {
                    if let Some(entry) = self.elevated_touch_ids.get_mut(&pt.id) {
                        entry.x = pt.x;
                        entry.y = pt.y;
                        entry.updated_at = now;
                        continue;
                    }
                    let (px, py) = bounds.normalized_to_pixel(pt.x, pt.y);
                    if self.elevated_ops.is_pointer_elevated(px, py)
                        && self.elevated_ops.is_pipe_ready()
                    {
                        self.elevated_touch_ids.insert(
                            pt.id,
                            ElevatedTouchEntry {
                                x: pt.x,
                                y: pt.y,
                                updated_at: now,
                            },
                        );
                        continue;
                    }
                    tracker_points.push(pt);
                }
                TouchPhase::Move => {
                    if let Some(entry) = self.elevated_touch_ids.get_mut(&pt.id) {
                        entry.x = pt.x;
                        entry.y = pt.y;
                        entry.updated_at = now;
                        continue;
                    }
                    tracker_points.push(pt);
                }
                TouchPhase::Up => {
                    if let Some(entry) = self.elevated_touch_ids.remove(&pt.id) {
                        let (px, py) = bounds.normalized_to_pixel(entry.x, entry.y);
                        let (vdx, vdy) = self.elevated_ops.pixel_to_vdesk_abs(px, py, bounds);
                        if !self.elevated_ops.dispatch_click_abs(vdx, vdy) {
                            self.error_count = self.error_count.saturating_add(1);
                            self.uipi_blocked_seq.fetch_add(1, Ordering::AcqRel);
                        }
                        continue;
                    }
                    tracker_points.push(pt);
                }
                TouchPhase::Cancel => {
                    if self.tracker.active_count() > 0 {
                        tracker_points.push(pt);
                    }
                }
            }
        }
        if tracker_points.is_empty() {
            return Ok(());
        }

        let filtered_ev = TouchEvent {
            points: tracker_points,
        };
        let batch = self.tracker.prepare_batch(&filtered_ev, bounds);
        if batch.is_empty() {
            return Ok(());
        }

        // Fallback for single-finger tap on elevated window when RelayDesktopService wasn't
        // ready at Down (or became ready mid-tap): always cancel any contact already sent to
        // the backend before returning early so kernel touch state never stays stuck down.
        if batch.len() == 1 && batch[0].action == ResolvedTouchAction::Up {
            let pt = batch[0];
            if self.elevated_ops.is_pointer_elevated(pt.px, pt.py) {
                let (vdx, vdy) = self.elevated_ops.pixel_to_vdesk_abs(pt.px, pt.py, bounds);
                if self.elevated_ops.dispatch_click_abs(vdx, vdy) {
                    if let Some(ref mut backend) = self.backend {
                        let cancel = cancel_fallback_batch(&batch);
                        if let Err(err) = backend.inject_batch(&cancel) {
                            self.error_count = self.error_count.saturating_add(1);
                            tracing::warn!(
                                %err,
                                backend = backend.name(),
                                "failed to cancel active touch contact on mid-tap elevated fallback"
                            );
                            self.tracker.reset();
                            self.backend = None;
                        }
                    }
                    return Ok(());
                }
                self.error_count = self.error_count.saturating_add(1);
                self.uipi_blocked_seq.fetch_add(1, Ordering::AcqRel);
            }
        }

        #[cfg(test)]
        if self.skip_os_backend && self.backend.is_none() {
            return Ok(());
        }

        #[cfg(windows)]
        if self.backend.is_none() {
            if !self.init_backoff.can_attempt(now) {
                self.tracker.reset();
                return Ok(());
            }
            match win_impl::WinTouchBackend::init() {
                Ok(b) => {
                    tracing::info!(
                        backend = b.name(),
                        "Windows native touch backend initialized"
                    );
                    self.init_backoff.record_success();
                    self.backend = Some(Box::new(b));
                }
                Err(err) => {
                    self.init_backoff.record_failure(now);
                    self.tracker.reset();
                    tracing::warn!(
                        %err,
                        "Windows touch injection temporarily unavailable; will retry with backoff"
                    );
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
    use crate::control::mouse_key::{cached_virtual_screen_rect, sync_thread_desktop};

    /// Fingertip contact half-size in physical pixels (8x8 px precision box for window close buttons).
    const CONTACT_RADIUS_PX: i32 = 4;
    const POINTER_FEEDBACK_DEFAULT_MODE: u32 = 1;

    pub(super) fn pixel_to_vdesk_abs(px: i32, py: i32, bounds: CaptureBounds) -> (i32, i32) {
        let (vx, vy, vw, vh) = cached_virtual_screen_rect(bounds);
        CaptureBounds::pixel_to_virtual_desktop_abs(px, py, vx, vy, vw, vh)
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

    impl TouchBackendOps for WinTouchBackend {
        fn name(&self) -> &'static str {
            Self::name(self)
        }

        fn inject_batch(&mut self, batch: &[ResolvedTouchContact]) -> Result<(), HostError> {
            Self::inject_batch(self, batch)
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

    #[test]
    fn elevated_tap_with_move_jitter_and_keepalive_refresh_dispatches_click_without_tracker_reset() {
        use std::sync::Mutex;

        struct MockElevatedOps {
            pipe_ready: bool,
            dispatched: Arc<Mutex<Vec<(i32, i32)>>>,
        }

        impl ElevatedTouchOps for MockElevatedOps {
            fn is_pointer_elevated(&self, _px: i32, _py: i32) -> bool {
                true
            }
            fn is_pipe_ready(&self) -> bool {
                self.pipe_ready
            }
            fn dispatch_click_abs(&self, vdx: i32, vdy: i32) -> bool {
                self.dispatched.lock().unwrap().push((vdx, vdy));
                true
            }
            fn pixel_to_vdesk_abs(&self, px: i32, py: i32, bounds: CaptureBounds) -> (i32, i32) {
                CaptureBounds::pixel_to_virtual_desktop_abs(
                    px,
                    py,
                    bounds.left,
                    bounds.top,
                    bounds.width,
                    bounds.height,
                )
            }
        }

        let dispatched = Arc::new(Mutex::new(Vec::new()));
        let bounds = Arc::new(RwLock::new(CaptureBounds::from_rect(0, 0, 1920, 1080)));
        let uipi_seq = Arc::new(AtomicU32::new(0));
        let mut handler = TouchHandler::with_test_elevated_ops(
            Arc::clone(&bounds),
            Arc::clone(&uipi_seq),
            Box::new(MockElevatedOps {
                pipe_ready: true,
                dispatched: Arc::clone(&dispatched),
            }),
        );

        // 1. Finger DOWN lands on elevated window -> stored in elevated_touch_ids, NOT tracker.
        handler
            .handle_touch_event(&TouchEvent {
                points: vec![TouchPoint {
                    id: 7,
                    phase: TouchPhase::Down,
                    x: 16384,
                    y: 16384,
                }],
            })
            .unwrap();
        assert_eq!(handler.active_count(), 0);
        assert_eq!(handler.elevated_active_count(), 1);
        assert!(dispatched.lock().unwrap().is_empty());

        // 2. Keepalive refresh (>40ms hold) must NOT inject stale UPDATE or reset tracker.
        handler.refresh_active_contacts();
        assert_eq!(handler.active_count(), 0);
        assert_eq!(handler.elevated_active_count(), 1);
        assert_eq!(handler.error_count(), 0);

        // 3. Intermediate MOVE jitter updates coords without entering tracker or resetting.
        handler
            .handle_touch_event(&TouchEvent {
                points: vec![TouchPoint {
                    id: 7,
                    phase: TouchPhase::Move,
                    x: 32768,
                    y: 32768,
                }],
            })
            .unwrap();
        assert_eq!(handler.active_count(), 0);
        assert_eq!(handler.elevated_active_count(), 1);

        // Another keepalive tick before release.
        handler.refresh_active_contacts();

        // 4. Finger UP -> removes id 7 and dispatches ClickAbs at latest updated coords!
        handler
            .handle_touch_event(&TouchEvent {
                points: vec![TouchPoint {
                    id: 7,
                    phase: TouchPhase::Up,
                    x: 32768,
                    y: 32768,
                }],
            })
            .unwrap();
        assert_eq!(handler.active_count(), 0);
        assert_eq!(handler.elevated_active_count(), 0);
        assert_eq!(handler.error_count(), 0);
        assert_eq!(uipi_seq.load(Ordering::Acquire), 0);

        let clicks = dispatched.lock().unwrap().clone();
        assert_eq!(clicks.len(), 1);
        let expected = CaptureBounds::from_rect(0, 0, 1920, 1080)
            .normalized_to_virtual_desktop_abs(32768, 32768, 0, 0, 1920, 1080);
        assert_eq!(clicks[0], expected);

        // 5. Cancel and reset_contacts clear elevated_touch_ids cleanly without dispatching click.
        handler
            .handle_touch_event(&TouchEvent {
                points: vec![TouchPoint {
                    id: 8,
                    phase: TouchPhase::Down,
                    x: 1000,
                    y: 1000,
                }],
            })
            .unwrap();
        assert_eq!(handler.elevated_active_count(), 1);
        handler
            .handle_touch_event(&TouchEvent {
                points: vec![TouchPoint {
                    id: 8,
                    phase: TouchPhase::Cancel,
                    x: 1000,
                    y: 1000,
                }],
            })
            .unwrap();
        assert_eq!(handler.elevated_active_count(), 0);
        assert_eq!(dispatched.lock().unwrap().len(), 1);

        handler
            .handle_touch_event(&TouchEvent {
                points: vec![TouchPoint {
                    id: 9,
                    phase: TouchPhase::Down,
                    x: 2000,
                    y: 2000,
                }],
            })
            .unwrap();
        assert_eq!(handler.elevated_active_count(), 1);
        handler.reset_contacts();
        assert_eq!(handler.elevated_active_count(), 0);
        assert_eq!(dispatched.lock().unwrap().len(), 1);
    }

    #[test]
    fn init_retry_backoff_backs_off_bounded_and_resets_on_success() {
        let mut backoff = InitRetryBackoff::default();
        let t0 = Instant::now();
        assert!(backoff.can_attempt(t0));

        backoff.record_failure(t0);
        assert_eq!(backoff.consecutive_failures(), 1);
        assert!(!backoff.can_attempt(t0 + Duration::from_millis(500)));
        assert!(backoff.can_attempt(t0 + Duration::from_secs(1)));

        // Repeated failures stay capped at TOUCH_INIT_BACKOFF_MAX.
        let mut now = t0 + Duration::from_secs(1);
        for _ in 0..8 {
            backoff.record_failure(now);
            now += TOUCH_INIT_BACKOFF_MAX;
        }
        backoff.record_failure(now);
        assert!(!backoff.can_attempt(now + TOUCH_INIT_BACKOFF_MAX - Duration::from_millis(1)));
        assert!(backoff.can_attempt(now + TOUCH_INIT_BACKOFF_MAX));

        backoff.record_success();
        assert_eq!(backoff.consecutive_failures(), 0);
        assert!(backoff.can_attempt(now));
    }

    #[test]
    fn prune_stale_elevated_touches_removes_only_expired_entries() {
        let now = Instant::now();
        let ttl = Duration::from_secs(30);
        let mut map = HashMap::new();
        map.insert(
            1,
            ElevatedTouchEntry {
                x: 100,
                y: 200,
                updated_at: now - Duration::from_secs(31),
            },
        );
        map.insert(
            2,
            ElevatedTouchEntry {
                x: 300,
                y: 400,
                updated_at: now - Duration::from_secs(5),
            },
        );

        assert_eq!(prune_stale_elevated_touches(&mut map, now, ttl), 1);
        assert!(!map.contains_key(&1));
        assert!(map.contains_key(&2));
    }

    #[test]
    fn mid_tap_elevated_fallback_cancels_active_backend_contact_before_returning() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Mutex;

        struct FlipElevatedOps {
            elevated: AtomicBool,
            pipe_ready: AtomicBool,
            clicks: Arc<Mutex<Vec<(i32, i32)>>>,
        }

        impl ElevatedTouchOps for FlipElevatedOps {
            fn is_pointer_elevated(&self, _px: i32, _py: i32) -> bool {
                self.elevated.load(Ordering::Acquire)
            }
            fn is_pipe_ready(&self) -> bool {
                self.pipe_ready.load(Ordering::Acquire)
            }
            fn dispatch_click_abs(&self, vdx: i32, vdy: i32) -> bool {
                self.clicks.lock().unwrap().push((vdx, vdy));
                true
            }
            fn pixel_to_vdesk_abs(&self, px: i32, py: i32, bounds: CaptureBounds) -> (i32, i32) {
                CaptureBounds::pixel_to_virtual_desktop_abs(
                    px,
                    py,
                    bounds.left,
                    bounds.top,
                    bounds.width,
                    bounds.height,
                )
            }
        }

        struct RecordingBackend {
            batches: Arc<Mutex<Vec<Vec<ResolvedTouchContact>>>>,
        }

        impl TouchBackendOps for RecordingBackend {
            fn name(&self) -> &'static str {
                "RecordingBackend"
            }
            fn inject_batch(&mut self, batch: &[ResolvedTouchContact]) -> Result<(), HostError> {
                self.batches.lock().unwrap().push(batch.to_vec());
                Ok(())
            }
        }

        let clicks = Arc::new(Mutex::new(Vec::new()));
        let batches = Arc::new(Mutex::new(Vec::new()));
        let ops = Arc::new(FlipElevatedOps {
            elevated: AtomicBool::new(false),
            pipe_ready: AtomicBool::new(true),
            clicks: Arc::clone(&clicks),
        });

        struct SharedOps(Arc<FlipElevatedOps>);
        impl ElevatedTouchOps for SharedOps {
            fn is_pointer_elevated(&self, px: i32, py: i32) -> bool {
                self.0.is_pointer_elevated(px, py)
            }
            fn is_pipe_ready(&self) -> bool {
                self.0.is_pipe_ready()
            }
            fn dispatch_click_abs(&self, vdx: i32, vdy: i32) -> bool {
                self.0.dispatch_click_abs(vdx, vdy)
            }
            fn pixel_to_vdesk_abs(&self, px: i32, py: i32, bounds: CaptureBounds) -> (i32, i32) {
                self.0.pixel_to_vdesk_abs(px, py, bounds)
            }
        }

        let mut handler = TouchHandler::with_test_backend_and_ops(
            Arc::new(RwLock::new(CaptureBounds::from_rect(0, 0, 1920, 1080))),
            Arc::new(AtomicU32::new(0)),
            Box::new(SharedOps(Arc::clone(&ops))),
            Box::new(RecordingBackend {
                batches: Arc::clone(&batches),
            }),
        );

        // Down goes into the OS touch backend normally.
        handler
            .handle_touch_event(&TouchEvent {
                points: vec![TouchPoint {
                    id: 3,
                    phase: TouchPhase::Down,
                    x: 16384,
                    y: 16384,
                }],
            })
            .unwrap();
        assert_eq!(batches.lock().unwrap().len(), 1);
        assert_eq!(batches.lock().unwrap()[0][0].action, ResolvedTouchAction::Down);

        // Window becomes elevated mid-tap; Up triggers ClickAbs AND cancels backend contact!
        ops.elevated.store(true, Ordering::Release);
        handler
            .handle_touch_event(&TouchEvent {
                points: vec![TouchPoint {
                    id: 3,
                    phase: TouchPhase::Up,
                    x: 16384,
                    y: 16384,
                }],
            })
            .unwrap();

        assert_eq!(clicks.lock().unwrap().len(), 1);
        let recorded = batches.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1].len(), 1);
        assert_eq!(recorded[1][0].id, 3);
        assert_eq!(recorded[1][0].action, ResolvedTouchAction::Cancel);
        assert_eq!(handler.active_count(), 0);
    }
}
