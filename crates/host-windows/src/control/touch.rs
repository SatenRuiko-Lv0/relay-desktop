use core_proto::frame::MAX_TOUCH_POINTS;
use core_proto::TouchEvent;

use crate::error::HostError;

pub struct TouchHandler {
    dry_run: bool,
    initialized: bool,
    injection_unavailable: bool,
}

impl TouchHandler {
    pub fn new(dry_run: bool) -> Self {
        Self {
            dry_run,
            initialized: false,
            injection_unavailable: false,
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
        if self.dry_run || self.injection_unavailable {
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
            if let Err(err) = win_impl::inject_touch(ev) {
                tracing::warn!(%err, "InjectTouchInput failed (may require elevated host or touch-capable desktop)");
            }
        }
        #[cfg(not(windows))]
        let _ = self.initialized;

        Ok(())
    }
}

#[cfg(windows)]
mod win_impl {
    use core_proto::TouchPhase;
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::UI::Input::Pointer::{
        InitializeTouchInjection, InjectTouchInput, POINTER_FLAGS, POINTER_FLAG_CANCELED,
        POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE, POINTER_FLAG_UP,
        POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_TOUCH_INFO, TOUCH_FEEDBACK_DEFAULT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, PT_TOUCH, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, TOUCH_MASK_CONTACTAREA, TOUCH_MASK_ORIENTATION, TOUCH_MASK_PRESSURE,
    };

    use super::*;

    pub fn init_touch() -> Result<(), HostError> {
        unsafe {
            InitializeTouchInjection(MAX_TOUCH_POINTS as u32, TOUCH_FEEDBACK_DEFAULT)
                .map_err(|e| HostError::Control(format!("InitializeTouchInjection failed: {e}")))
        }
    }

    pub fn inject_touch(ev: &TouchEvent) -> Result<(), HostError> {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

            let mut contacts = Vec::with_capacity(ev.points.len());
            for pt in &ev.points {
                let px = vx + ((pt.x as i64 * (vw as i64 - 1)) / 65535) as i32;
                let py = vy + ((pt.y as i64 * (vh as i64 - 1)) / 65535) as i32;
                let flags: POINTER_FLAGS = match pt.phase {
                    TouchPhase::Down => {
                        POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    }
                    TouchPhase::Move => {
                        POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    }
                    TouchPhase::Up => POINTER_FLAG_UP,
                    TouchPhase::Cancel => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
                };
                contacts.push(POINTER_TOUCH_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_TOUCH,
                        pointerId: pt.id,
                        pointerFlags: flags,
                        ptPixelLocation: POINT { x: px, y: py },
                        ..Default::default()
                    },
                    touchFlags: 0,
                    touchMask: TOUCH_MASK_CONTACTAREA
                        | TOUCH_MASK_ORIENTATION
                        | TOUCH_MASK_PRESSURE,
                    rcContact: RECT {
                        left: px - 2,
                        top: py - 2,
                        right: px + 2,
                        bottom: py + 2,
                    },
                    orientation: 90,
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
    use core_proto::{TouchPhase, TouchPoint};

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
}
