pub mod audio;
pub mod clipboard;
pub mod cursor;
pub mod mouse_key;
pub mod touch;
pub mod unicode;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use core_client::InputEvent;
use core_proto::{ClipboardSync, CursorState};
use serde::{Deserialize, Serialize};

use crate::capture::CaptureBounds;
use crate::error::HostError;

pub use audio::{AudioCapturer, NullAudioCapturer};
pub use clipboard::ClipboardHandler;
pub use cursor::{
    query_os_cursor_info_in_bounds, query_os_cursor_normalized,
    query_os_cursor_normalized_in_bounds, CapturedCursor, CursorSample, CursorShapeWatcher,
};
pub use mouse_key::{is_process_elevated, MouseKeyHandler};
pub use touch::TouchHandler;
pub use unicode::UnicodeImeHandler;

pub const MAX_RECORDED_INPUTS: usize = 256;

/// JSON-serializable input telemetry record exposed via `/host/state` (`received_inputs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputRecord {
    MouseMoveRel {
        dx: i32,
        dy: i32,
    },
    MouseMoveAbs {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: u8,
        pressed: bool,
    },
    MouseWheel {
        dx: i16,
        dy: i16,
    },
    TouchEvent {
        count: usize,
    },
    KeyEvent {
        scancode: u16,
        vk: u16,
        pressed: bool,
        modifiers: u8,
    },
    UnicodeText {
        text: String,
    },
    ClipboardSync {
        seq_hash: u64,
        text: String,
    },
}

struct VirtualCursorState {
    x: u16,
    y: u16,
    cursor_hash: u64,
    visible: bool,
}

/// Dispatches decoded remote input & clipboard events to Windows OS injectors
/// (or safe dry-run mode) and maintains the bounded `received_inputs` ring buffer
/// plus virtual cursor coordinates for `CURSOR_STATE` feedback.
pub struct ControlDispatcher {
    dry_run: bool,
    capture_bounds: Arc<RwLock<CaptureBounds>>,
    uipi_blocked_seq: Arc<AtomicU32>,
    mouse_key: MouseKeyHandler,
    touch: Mutex<TouchHandler>,
    unicode: UnicodeImeHandler,
    clipboard: Mutex<ClipboardHandler>,
    cursor: Mutex<CursorShapeWatcher>,
    virtual_cursor: Mutex<VirtualCursorState>,
    recorded_inputs: Mutex<VecDeque<InputRecord>>,
}

impl ControlDispatcher {
    pub fn new(dry_run: bool) -> Self {
        let capture_bounds = Arc::new(RwLock::new(CaptureBounds::primary_default()));
        let uipi_blocked_seq = Arc::new(AtomicU32::new(0));
        Self {
            dry_run,
            mouse_key: MouseKeyHandler::with_capture_bounds_and_uipi(
                dry_run,
                Arc::clone(&capture_bounds),
                Arc::clone(&uipi_blocked_seq),
            ),
            touch: Mutex::new(TouchHandler::with_capture_bounds_and_uipi(
                dry_run,
                Arc::clone(&capture_bounds),
                Arc::clone(&uipi_blocked_seq),
            )),
            unicode: UnicodeImeHandler::with_uipi(dry_run, Arc::clone(&uipi_blocked_seq)),
            clipboard: Mutex::new(ClipboardHandler::new(dry_run)),
            cursor: Mutex::new(CursorShapeWatcher::with_capture_bounds(
                dry_run,
                Arc::clone(&capture_bounds),
            )),
            capture_bounds,
            uipi_blocked_seq,
            virtual_cursor: Mutex::new(VirtualCursorState {
                x: 32768,
                y: 32768,
                cursor_hash: 1,
                visible: true,
            }),
            recorded_inputs: Mutex::new(VecDeque::with_capacity(MAX_RECORDED_INPUTS)),
        }
    }

    pub fn uipi_blocked_seq(&self) -> u32 {
        self.uipi_blocked_seq.load(Ordering::Acquire)
    }

    pub fn capture_bounds_handle(&self) -> Arc<RwLock<CaptureBounds>> {
        Arc::clone(&self.capture_bounds)
    }

    pub fn set_capture_bounds(&self, bounds: CaptureBounds) {
        *self
            .capture_bounds
            .write()
            .unwrap_or_else(|e| e.into_inner()) = bounds;
    }

    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn blocked_input_count(&self) -> u64 {
        self.mouse_key
            .blocked_input_count()
            .saturating_add(
                self.touch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .error_count(),
            )
            .saturating_add(self.unicode.blocked_input_count())
    }

    pub fn refresh_active_touches(&self) {
        self.touch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refresh_active_contacts();
    }

    fn push_record(&self, rec: InputRecord) {
        let mut q = self
            .recorded_inputs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if q.len() >= MAX_RECORDED_INPUTS {
            q.pop_front();
        }
        q.push_back(rec);
    }

    pub fn received_inputs(&self) -> Vec<InputRecord> {
        self.recorded_inputs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn clipboard_text(&self) -> String {
        self.clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_text()
            .to_owned()
    }

    pub fn dispatch_input(&self, ev: &InputEvent) -> Result<Option<CursorState>, HostError> {
        match ev {
            InputEvent::MouseMoveRel(m) => {
                self.mouse_key.handle_mouse_move_rel(*m)?;
                self.push_record(InputRecord::MouseMoveRel { dx: m.dx, dy: m.dy });
                let bounds = *self
                    .capture_bounds
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                let mut cur = self
                    .virtual_cursor
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !self.dry_run {
                    if let Some((nx, ny, visible)) = query_os_cursor_info_in_bounds(bounds) {
                        cur.x = nx;
                        cur.y = ny;
                        cur.visible = visible;
                    }
                } else {
                    cur.x = (cur.x as i32).saturating_add(m.dx).clamp(0, 65535) as u16;
                    cur.y = (cur.y as i32).saturating_add(m.dy).clamp(0, 65535) as u16;
                }
                Ok(Some(CursorState {
                    visible: cur.visible,
                    x: cur.x,
                    y: cur.y,
                    cursor_hash: cur.cursor_hash,
                }))
            }
            InputEvent::MouseMoveAbs(m) => {
                self.mouse_key.handle_mouse_move_abs(*m)?;
                self.push_record(InputRecord::MouseMoveAbs { x: m.x, y: m.y });
                let bounds = *self
                    .capture_bounds
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                let mut cur = self
                    .virtual_cursor
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                // Always echo the exact requested absolute coordinate so an immediate
                // GetCursorInfo() race right after SendInput never sends back a stale pre-move pos.
                if !self.dry_run {
                    if let Some((_nx, _ny, visible)) = query_os_cursor_info_in_bounds(bounds) {
                        cur.visible = visible;
                    }
                }
                cur.x = m.x;
                cur.y = m.y;
                Ok(Some(CursorState {
                    visible: cur.visible,
                    x: cur.x,
                    y: cur.y,
                    cursor_hash: cur.cursor_hash,
                }))
            }
            InputEvent::MouseButton(b) => {
                self.mouse_key.handle_mouse_button(*b)?;
                self.push_record(InputRecord::MouseButton {
                    button: b.button as u8,
                    pressed: b.pressed,
                });
                Ok(None)
            }
            InputEvent::MouseWheel(w) => {
                self.mouse_key.handle_mouse_wheel(*w)?;
                self.push_record(InputRecord::MouseWheel { dx: w.dx, dy: w.dy });
                Ok(None)
            }
            InputEvent::TouchEvent(t) => {
                self.touch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .handle_touch_event(t)?;
                self.push_record(InputRecord::TouchEvent {
                    count: t.points.len(),
                });
                Ok(None)
            }
            InputEvent::KeyEvent(k) => {
                self.mouse_key.handle_key_event(*k)?;
                self.push_record(InputRecord::KeyEvent {
                    scancode: k.scancode,
                    vk: k.vk,
                    pressed: k.pressed,
                    modifiers: k.modifiers,
                });
                Ok(None)
            }
            InputEvent::UnicodeText(u) => {
                self.unicode.handle_unicode_text(&u.text)?;
                if !u.text.is_empty() {
                    self.push_record(InputRecord::UnicodeText {
                        text: u.text.clone(),
                    });
                }
                Ok(None)
            }
        }
    }

    pub fn dispatch_remote_clipboard(&self, sync: &ClipboardSync) -> Result<bool, HostError> {
        let applied = self
            .clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .apply_remote(sync)?;
        if applied {
            self.push_record(InputRecord::ClipboardSync {
                seq_hash: sync.seq_hash,
                text: sync.text.clone(),
            });
        }
        Ok(applied)
    }

    pub fn poll_local_clipboard(&self) -> Result<Option<ClipboardSync>, HostError> {
        self.clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .poll_local_change()
    }

    pub fn poll_cursor_shape(&self) -> Option<CapturedCursor> {
        let res = self
            .cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .poll_if_changed();
        if let Some(ref c) = res {
            let mut cur = self
                .virtual_cursor
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cur.visible = c.state.visible;
            cur.x = c.state.x;
            cur.y = c.state.y;
            if let Some(ref img) = c.image {
                cur.cursor_hash = img.cursor_hash;
            }
        }
        res
    }

    /// Processes a synthetic cursor sample (used by tests to verify hidden/visible state propagation).
    pub fn apply_cursor_sample(&self, sample: CursorSample) -> Option<CapturedCursor> {
        let res = self
            .cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process_sample(sample);
        if let Some(ref c) = res {
            let mut cur = self
                .virtual_cursor
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cur.visible = c.state.visible;
            cur.x = c.state.x;
            cur.y = c.state.y;
            if let Some(ref img) = c.image {
                cur.cursor_hash = img.cursor_hash;
            }
        }
        res
    }

    pub fn reset_session_caches(&self) {
        self.mouse_key.release_all_buttons();
        let _ = self.mouse_key.release_all_keys();
        self.touch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_contacts();
        self.clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_session_cache();
        self.cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_session_cache();
        let mut cur = self
            .virtual_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cur.x = 32768;
        cur.y = 32768;
        cur.cursor_hash = 1;
        cur.visible = true;
    }

    pub fn active_touch_count(&self) -> usize {
        self.touch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_count()
    }

    pub fn pressed_mouse_buttons_mask(&self) -> u8 {
        self.mouse_key.pressed_buttons_mask()
    }

    pub fn pressed_keys(&self) -> Vec<(u16, u16)> {
        self.mouse_key.pressed_keys()
    }

    pub fn pressed_keys_count(&self) -> usize {
        self.mouse_key.pressed_keys_count()
    }
}

#[cfg(test)]
mod tests {
    use core_proto::{
        KeyEvent, MouseButton, MouseButtonEvent, MouseMoveAbs, MouseMoveRel, TouchEvent,
        TouchPhase, TouchPoint, UnicodeText,
    };

    use super::*;

    #[test]
    fn dispatcher_dry_run_records_inputs_and_returns_cursor_state() {
        let d = ControlDispatcher::new(true);

        let cs1 = d
            .dispatch_input(&InputEvent::MouseMoveRel(MouseMoveRel { dx: 10, dy: -5 }))
            .unwrap()
            .expect("MouseMoveRel must emit CursorState");
        assert_eq!(cs1.x, 32778);
        assert_eq!(cs1.y, 32763);

        let cs2 = d
            .dispatch_input(&InputEvent::MouseMoveAbs(MouseMoveAbs { x: 16384, y: 32768 }))
            .unwrap()
            .expect("MouseMoveAbs must emit CursorState");
        assert_eq!(cs2.x, 16384);
        assert_eq!(cs2.y, 32768);

        d.dispatch_input(&InputEvent::MouseButton(MouseButtonEvent {
            button: MouseButton::Left,
            pressed: true,
        }))
        .unwrap();
        d.dispatch_input(&InputEvent::KeyEvent(KeyEvent {
            scancode: 0xE048,
            vk: 0x26,
            pressed: true,
            modifiers: 0,
        }))
        .unwrap();
        d.dispatch_input(&InputEvent::TouchEvent(TouchEvent {
            points: vec![TouchPoint {
                id: 0,
                phase: TouchPhase::Down,
                x: 1000,
                y: 2000,
            }],
        }))
        .unwrap();
        d.dispatch_input(&InputEvent::UnicodeText(UnicodeText {
            text: "你好，远程桌面".into(),
        }))
        .unwrap();

        let recs = d.received_inputs();
        assert_eq!(recs.len(), 6);
        assert_eq!(
            recs[3],
            InputRecord::KeyEvent {
                scancode: 0xE048,
                vk: 0x26,
                pressed: true,
                modifiers: 0
            }
        );
        assert_eq!(
            recs[5],
            InputRecord::UnicodeText {
                text: "你好，远程桌面".into()
            }
        );
    }

    #[test]
    fn dispatcher_clipboard_suppresses_echo_loops() {
        let d = ControlDispatcher::new(true);
        let sync = ClipboardSync {
            seq_hash: 0x1122,
            text: "hello".into(),
        };
        assert!(d.dispatch_remote_clipboard(&sync).unwrap());
        assert!(!d.dispatch_remote_clipboard(&sync).unwrap());
        assert_eq!(d.clipboard_text(), "hello");
        assert_eq!(d.received_inputs().len(), 1);
    }

    #[test]
    fn dispatcher_mouse_move_rel_saturates_without_overflow() {
        let d = ControlDispatcher::new(true);
        let cs_max = d
            .dispatch_input(&InputEvent::MouseMoveRel(MouseMoveRel {
                dx: i32::MAX,
                dy: i32::MIN,
            }))
            .unwrap()
            .unwrap();
        assert_eq!(cs_max.x, 65535);
        assert_eq!(cs_max.y, 0);
    }

    #[test]
    fn dispatcher_mouse_move_abs_echoes_exact_requested_coords() {
        let d = ControlDispatcher::new(true);
        for (x, y) in [(0u16, 0u16), (12345u16, 54321u16), (65535u16, 32768u16)] {
            let cs = d
                .dispatch_input(&InputEvent::MouseMoveAbs(MouseMoveAbs { x, y }))
                .unwrap()
                .expect("MouseMoveAbs must echo CursorState");
            assert_eq!(cs.x, x);
            assert_eq!(cs.y, y);
        }
    }

    #[test]
    fn reset_session_caches_clears_active_touches_and_pressed_mouse_buttons() {
        let d = ControlDispatcher::new(true);
        d.dispatch_input(&InputEvent::MouseButton(MouseButtonEvent {
            button: MouseButton::Left,
            pressed: true,
        }))
        .unwrap();
        d.dispatch_input(&InputEvent::MouseButton(MouseButtonEvent {
            button: MouseButton::Right,
            pressed: true,
        }))
        .unwrap();
        d.dispatch_input(&InputEvent::TouchEvent(TouchEvent {
            points: vec![
                TouchPoint { id: 0, phase: TouchPhase::Down, x: 1000, y: 2000 },
                TouchPoint { id: 1, phase: TouchPhase::Down, x: 4000, y: 5000 },
            ],
        }))
        .unwrap();

        assert_ne!(d.pressed_mouse_buttons_mask(), 0);
        assert_eq!(d.active_touch_count(), 2);

        d.reset_session_caches();
        assert_eq!(d.pressed_mouse_buttons_mask(), 0);
        assert_eq!(d.active_touch_count(), 0);
    }

    #[test]
    fn reset_session_caches_allows_reconnecting_clipboard_wire_seq() {
        let d = ControlDispatcher::new(true);
        assert!(d
            .dispatch_remote_clipboard(&ClipboardSync {
                seq_hash: 1,
                text: "first".into(),
            })
            .unwrap());
        // Same wire seq within same session is deduplicated.
        assert!(!d
            .dispatch_remote_clipboard(&ClipboardSync {
                seq_hash: 1,
                text: "second".into(),
            })
            .unwrap());

        d.reset_session_caches();
        // After reconnect cache reset, wire seq 1 with new text is accepted.
        assert!(d
            .dispatch_remote_clipboard(&ClipboardSync {
                seq_hash: 1,
                text: "second".into(),
            })
            .unwrap());
        assert_eq!(d.clipboard_text(), "second");
    }
}
