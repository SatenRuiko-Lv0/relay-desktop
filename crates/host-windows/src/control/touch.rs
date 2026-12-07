use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use core_proto::frame::MAX_TOUCH_POINTS;
use core_proto::{TouchEvent, TouchPhase};

use crate::capture::CaptureBounds;
use crate::error::HostError;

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
    pub primary: bool,
}

/// Host-side touch contact state machine modeled after Sunshine's Win32 touch injector.
///
/// Windows `InjectTouchInput` requires:
/// 1. Every call must include ALL currently active contacts (omitted fingers fail with
///    `ERROR_INVALID_PARAMETER` or get stuck).
/// 2. `POINTER_FLAG_DOWN` may only be sent for contacts not yet active; already-active IDs
///    must transition to `POINTER_FLAG_UPDATE`.
/// 3. `POINTER_FLAG_UP` / `CANCELED` may only be sent for contacts currently active.
/// 4. The primary contact carries `POINTER_FLAG_PRIMARY` so Windows Shell / Edge / WinUI
///    properly recognize taps, drags, scrolling, and press-and-hold right-click.
#[derive(Debug, Default)]
pub struct TouchContactTracker {
    active_contacts: BTreeMap<u32, (i32, i32)>,
    primary_id: Option<u32>,
}

impl TouchContactTracker {
    pub fn reset(&mut self) {
        self.active_contacts.clear();
        self.primary_id = None;
    }

    pub fn active_count(&self) -> usize {
        self.active_contacts.len()
    }

    /// Resolves an incoming `TouchEvent` against `bounds` and active contact state, producing
    /// a strictly valid full-frame contact slice ready for `InjectTouchInput`.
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
                        if self.primary_id.is_none() {
                            self.primary_id = Some(pt.id);
                        }
                    }
                }
                TouchPhase::Move => {
                    if self.active_contacts.contains_key(&pt.id) {
                        frame_actions.insert(pt.id, (px, py, ResolvedTouchAction::Update));
                    } else if self.active_contacts.len() + count_new_downs(&frame_actions)
                        < MAX_TOUCH_POINTS
                    {
                        frame_actions.insert(pt.id, (px, py, ResolvedTouchAction::Down));
                        if self.primary_id.is_none() {
                            self.primary_id = Some(pt.id);
                        }
                    }
                }
                TouchPhase::Up => {
                    if self.active_contacts.contains_key(&pt.id) {
                        frame_actions.insert(pt.id, (px, py, ResolvedTouchAction::Up));
                    }
                }
                TouchPhase::Cancel => {
                    if self.active_contacts.contains_key(&pt.id) {
                        frame_actions.insert(pt.id, (px, py, ResolvedTouchAction::Cancel));
                    }
                }
            }
        }

        // Ensure every other currently active contact is included as UPDATE in the same frame.
        for (&id, &(px, py)) in &self.active_contacts {
            frame_actions
                .entry(id)
                .or_insert((px, py, ResolvedTouchAction::Update));
        }

        let mut batch = Vec::with_capacity(frame_actions.len().min(MAX_TOUCH_POINTS));
        let mut primary_lifted = false;
        for (&id, &(px, py, action)) in frame_actions.iter().take(MAX_TOUCH_POINTS) {
            let primary = self.primary_id == Some(id);
            batch.push(ResolvedTouchContact {
                id,
                px,
                py,
                action,
                primary,
            });
            match action {
                ResolvedTouchAction::Down | ResolvedTouchAction::Update => {
                    self.active_contacts.insert(id, (px, py));
                }
                ResolvedTouchAction::Up | ResolvedTouchAction::Cancel => {
                    self.active_contacts.remove(&id);
                    if primary {
                        primary_lifted = true;
                    }
                }
            }
        }

        if primary_lifted || self.active_contacts.is_empty() {
            self.primary_id = None;
        }
        batch
    }

    /// Generates CANCEL contacts for every currently active finger (used on disconnect/reset).
    pub fn cancel_all(&mut self) -> Vec<ResolvedTouchContact> {
        if self.active_contacts.is_empty() {
            self.primary_id = None;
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
                primary: self.primary_id == Some(id),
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
    initialized: bool,
    injection_unavailable: bool,
    capture_bounds: Arc<RwLock<CaptureBounds>>,
    tracker: TouchContactTracker,
}

impl TouchHandler {
    pub fn new(dry_run: bool) -> Self {
        Self::with_capture_bounds(dry_run, Arc::new(RwLock::new(CaptureBounds::primary_default())))
    }

    pub fn with_capture_bounds(
        dry_run: bool,
        capture_bounds: Arc<RwLock<CaptureBounds>>,
    ) -> Self {
        Self {
            dry_run,
            initialized: false,
            injection_unavailable: false,
            capture_bounds,
            tracker: TouchContactTracker::default(),
        }
    }

    pub fn reset_contacts(&mut self) {
        let cancel_batch = self.tracker.cancel_all();
        if self.dry_run || self.injection_unavailable || !self.initialized || cancel_batch.is_empty()
        {
            return;
        }
        #[cfg(windows)]
        {
            let _ = win_impl::inject_batch(&cancel_batch);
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
            if !self.initialized {
                if let Err(err) = win_impl::init_touch() {
                    tracing::warn!(%err, "InitializeTouchInjection unavailable in current session; falling back gracefully");
                    self.injection_unavailable = true;
                    return Ok(());
                }
                self.initialized = true;
            }
            if let Err(err) = win_impl::inject_batch(&batch) {
                tracing::warn!(
                    %err,
                    contacts = batch.len(),
                    "InjectTouchInput failed; resetting touch contact state"
                );
                // Clear local state and allow clean re-initialization after UAC/desktop switches.
                self.tracker.reset();
                self.initialized = false;
            }
        }
        #[cfg(not(windows))]
        let _ = self.initialized;

        Ok(())
    }
}

#[cfg(windows)]
mod win_impl {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::UI::Input::Pointer::{
        InitializeTouchInjection, InjectTouchInput, POINTER_FLAGS, POINTER_FLAG_CANCELED,
        POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE, POINTER_FLAG_PRIMARY,
        POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_TOUCH_INFO,
        TOUCH_FEEDBACK_DEFAULT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        PT_TOUCH, TOUCH_MASK_CONTACTAREA, TOUCH_MASK_PRESSURE,
    };

    use super::*;

    /// Fingertip contact half-size in physical pixels (12x12 px box), allowing Windows
    /// touch-targeting heuristics to work cleanly on small Win32 & UWP controls.
    const CONTACT_RADIUS_PX: i32 = 6;

    pub fn init_touch() -> Result<(), HostError> {
        unsafe {
            InitializeTouchInjection(MAX_TOUCH_POINTS as u32, TOUCH_FEEDBACK_DEFAULT)
                .map_err(|e| HostError::Control(format!("InitializeTouchInjection failed: {e}")))
        }
    }

    pub fn inject_batch(batch: &[ResolvedTouchContact]) -> Result<(), HostError> {
        if batch.is_empty() {
            return Ok(());
        }
        unsafe {
            let mut contacts = Vec::with_capacity(batch.len());
            for pt in batch {
                let mut flags: POINTER_FLAGS = match pt.action {
                    ResolvedTouchAction::Down => {
                        POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    }
                    ResolvedTouchAction::Update => {
                        POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    }
                    ResolvedTouchAction::Up => POINTER_FLAG_UP,
                    ResolvedTouchAction::Cancel => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
                };
                if pt.primary {
                    flags |= POINTER_FLAG_PRIMARY;
                }
                contacts.push(POINTER_TOUCH_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_TOUCH,
                        pointerId: pt.id,
                        pointerFlags: flags,
                        ptPixelLocation: POINT { x: pt.px, y: pt.py },
                        ..Default::default()
                    },
                    touchFlags: 0,
                    touchMask: TOUCH_MASK_CONTACTAREA | TOUCH_MASK_PRESSURE,
                    rcContact: RECT {
                        left: pt.px - CONTACT_RADIUS_PX,
                        top: pt.py - CONTACT_RADIUS_PX,
                        right: pt.px + CONTACT_RADIUS_PX,
                        bottom: pt.py + CONTACT_RADIUS_PX,
                    },
                    orientation: 0,
                    pressure: 512,
                    ..Default::default()
                });
            }
            InjectTouchInput(&contacts)
                .map_err(|e| HostError::Control(format!("InjectTouchInput failed: {e}")))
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
    fn touch_tracker_keeps_all_active_contacts_sets_primary_and_maps_capture_bounds() {
        let mut tracker = TouchContactTracker::default();
        // Captured primary monitor (0, 0, 2560, 1600) even when left monitor exists
        let bounds = CaptureBounds::from_rect(0, 0, 2560, 1600);

        // 1) Finger 0 down at top-left -> DOWN + PRIMARY at (0, 0)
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
        assert!(b1[0].primary);

        // 2) Finger 1 down alone (without finger 0 in delta) -> batch MUST still include finger 0 as UPDATE+PRIMARY!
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
        assert!(b2[0].primary);
        assert_eq!(b2[1].id, 1);
        assert_eq!(b2[1].px, 2559);
        assert_eq!(b2[1].py, 1599);
        assert_eq!(b2[1].action, ResolvedTouchAction::Down);
        assert!(!b2[1].primary);

        // 3) Duplicate DOWN on already-active finger 0 degrades safely to UPDATE (never invalid!)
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
        assert_eq!(b3.len(), 2);
        assert_eq!(b3[0].action, ResolvedTouchAction::Update);
        assert_eq!(b3[0].px, 1280);
        assert_eq!(b3[0].py, 800);

        // 4) Unknown UP for finger 99 is ignored without breaking active contacts
        let b4 = tracker.prepare_batch(
            &TouchEvent {
                points: vec![TouchPoint {
                    id: 99,
                    phase: TouchPhase::Up,
                    x: 0,
                    y: 0,
                }],
            },
            bounds,
        );
        assert_eq!(b4.len(), 2);
        assert!(b4.iter().all(|c| c.id != 99));

        // 5) Lift both fingers cleanly
        let b5 = tracker.prepare_batch(
            &TouchEvent {
                points: vec![
                    TouchPoint {
                        id: 0,
                        phase: TouchPhase::Up,
                        x: 32768,
                        y: 32768,
                    },
                    TouchPoint {
                        id: 1,
                        phase: TouchPhase::Up,
                        x: 65535,
                        y: 65535,
                    },
                ],
            },
            bounds,
        );
        assert_eq!(b5.len(), 2);
        assert!(b5.iter().all(|c| c.action == ResolvedTouchAction::Up));
        assert_eq!(tracker.active_count(), 0);
    }
}
