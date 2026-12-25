use core_proto::ClipboardSync;

use crate::error::HostError;
use crate::pipeline::hash_frame_bytes;

/// Bidirectional clipboard handler with unified `last_synced_hash` anti-echo loop suppression
/// (`INP-08`) so `A -> B -> A` repeats are never dropped due to stale opposite-direction hashes.
pub struct ClipboardHandler {
    dry_run: bool,
    last_synced_hash: Option<u64>,
    last_synced_wire_seq: Option<u64>,
    last_os_seq_num: u32,
    current_text: String,
}

impl ClipboardHandler {
    pub fn new(dry_run: bool) -> Self {
        let initial_seq = Self::os_sequence_number(dry_run);
        Self {
            dry_run,
            last_synced_hash: None,
            last_synced_wire_seq: None,
            last_os_seq_num: initial_seq,
            current_text: String::new(),
        }
    }

    pub fn current_text(&self) -> &str {
        &self.current_text
    }

    /// Clears the per-session remote wire sequence deduplication state so a reconnecting
    /// viewer whose `seq_hash` counter restarts (e.g. from `1`) never drops its first sync.
    pub fn reset_session_cache(&mut self) {
        self.last_synced_wire_seq = None;
    }

    pub fn compute_seq_hash(text: &str) -> u64 {
        hash_frame_bytes(text.as_bytes())
    }

    /// Applies a `CLIPBOARD_SYNC` received from the remote client.
    /// Returns `Ok(false)` if suppressed as a duplicate or echo loop, or if the OS write failed
    /// (leaving dedup state untouched so a subsequent retry can succeed).
    pub fn apply_remote(&mut self, sync: &ClipboardSync) -> Result<bool, HostError> {
        let dry_run = self.dry_run;
        self.apply_remote_with(sync, |text| {
            if dry_run {
                return Ok(());
            }
            #[cfg(windows)]
            {
                win_impl::write_unicode_clipboard(text)
            }
            #[cfg(not(windows))]
            {
                let _ = text;
                Ok(())
            }
        })
    }

    fn apply_remote_with<F>(&mut self, sync: &ClipboardSync, writer: F) -> Result<bool, HostError>
    where
        F: FnOnce(&str) -> Result<(), HostError>,
    {
        sync.validate()?;
        if sync.text.is_empty() {
            return Ok(false);
        }
        let content_hash = Self::compute_seq_hash(&sync.text);
        if self.last_synced_wire_seq == Some(sync.seq_hash)
            || (self.last_synced_hash == Some(content_hash) && self.current_text == sync.text)
        {
            return Ok(false);
        }

        if let Err(err) = writer(&sync.text) {
            tracing::debug!(%err, "Win32 SetClipboardData failed; keeping dedup state for retry");
            return Ok(false);
        }

        self.last_synced_hash = Some(content_hash);
        self.last_synced_wire_seq = Some(sync.seq_hash);
        self.current_text = sync.text.clone();
        if !self.dry_run {
            self.last_os_seq_num = Self::os_sequence_number(false);
        }

        Ok(true)
    }

    /// Processes a newly read local clipboard string against the unified synced hash, returning
    /// `Some(ClipboardSync)` if it represents new local content (updating the unified synced hash
    /// and clearing any prior inbound wire seq so subsequent `A -> B -> A` repeats succeed).
    pub fn on_local_clipboard_text(&mut self, text: &str) -> Option<ClipboardSync> {
        if text.is_empty() || text.len() > core_proto::frame::MAX_CLIPBOARD_LEN {
            return None;
        }
        let h = Self::compute_seq_hash(text);
        if self.last_synced_hash == Some(h) && self.current_text == text {
            return None;
        }
        self.last_synced_hash = Some(h);
        self.last_synced_wire_seq = Some(h);
        self.current_text = text.to_owned();
        Some(ClipboardSync {
            seq_hash: h,
            text: text.to_owned(),
        })
    }

    /// Polls local Windows clipboard for new user copies, returning `Some(ClipboardSync)`
    /// only when the content did not originate from an inbound remote sync.
    pub fn poll_local_change(&mut self) -> Result<Option<ClipboardSync>, HostError> {
        if self.dry_run {
            return Ok(None);
        }
        #[cfg(windows)]
        {
            let seq = Self::os_sequence_number(false);
            self.poll_local_change_with(seq, win_impl::read_unicode_clipboard)
        }
        #[cfg(not(windows))]
        {
            Ok(None)
        }
    }

    #[cfg(any(windows, test))]
    fn poll_local_change_with<F>(
        &mut self,
        seq: u32,
        reader: F,
    ) -> Result<Option<ClipboardSync>, HostError>
    where
        F: FnOnce() -> Result<ClipboardRead, HostError>,
    {
        if seq == self.last_os_seq_num {
            return Ok(None);
        }
        match reader()? {
            ClipboardRead::OpenFailed => Ok(None),
            ClipboardRead::Empty => {
                self.last_os_seq_num = seq;
                Ok(None)
            }
            ClipboardRead::Text(text) => {
                self.last_os_seq_num = seq;
                Ok(self.on_local_clipboard_text(&text))
            }
        }
    }

    fn os_sequence_number(dry_run: bool) -> u32 {
        if dry_run {
            return 0;
        }
        #[cfg(windows)]
        unsafe {
            windows::Win32::System::DataExchange::GetClipboardSequenceNumber()
        }
        #[cfg(not(windows))]
        {
            0
        }
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClipboardRead {
    OpenFailed,
    Empty,
    Text(String),
}

/// Bounds a raw UTF-16 code-unit length scan to `max_bytes + 1` units so oversized clipboard
/// buffers never cause unbounded scans or multi-hundred-MB `String` allocations.
#[cfg(any(windows, test))]
pub(crate) fn bounded_utf16_scan_len(total_u16_units: usize, max_bytes: usize) -> usize {
    total_u16_units.min(max_bytes.saturating_add(1))
}

/// Decodes a bounded UTF-16 clipboard slice (stopping at the first NUL) and returns `None`
/// if it is empty or exceeds `MAX_CLIPBOARD_LEN` before allocating an oversized `String`.
#[cfg(any(windows, test))]
pub(crate) fn decode_bounded_utf16_clipboard(units: &[u16]) -> Option<String> {
    let max_len = core_proto::frame::MAX_CLIPBOARD_LEN;
    let scan_len = bounded_utf16_scan_len(units.len(), max_len);
    let content_len = match units[..scan_len].iter().position(|&c| c == 0) {
        Some(pos) => pos,
        None => {
            if scan_len > max_len {
                return None;
            }
            scan_len
        }
    };
    if content_len == 0 || content_len > max_len {
        return None;
    }
    let text = String::from_utf16_lossy(&units[..content_len]);
    if text.is_empty() || text.len() > max_len {
        return None;
    }
    Some(text)
}

#[cfg(windows)]
mod win_impl {
    use std::time::Duration;

    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    use super::*;

    const CLIPBOARD_OPEN_RETRIES: usize = 3;
    const CLIPBOARD_OPEN_RETRY_DELAY: Duration = Duration::from_millis(15);

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    unsafe fn open_clipboard_with_retry() -> Result<(), windows::core::Error> {
        let mut attempt = 0;
        loop {
            match OpenClipboard(None) {
                Ok(()) => return Ok(()),
                Err(_) if attempt < CLIPBOARD_OPEN_RETRIES => {
                    attempt += 1;
                    std::thread::sleep(CLIPBOARD_OPEN_RETRY_DELAY);
                }
                Err(err) => return Err(err),
            }
        }
    }

    pub fn write_unicode_clipboard(text: &str) -> Result<(), HostError> {
        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        utf16.push(0);
        let byte_len = utf16.len() * 2;

        unsafe {
            open_clipboard_with_retry()
                .map_err(|e| HostError::Control(format!("OpenClipboard failed: {e}")))?;
            let _guard = ClipboardGuard;
            EmptyClipboard()
                .map_err(|e| HostError::Control(format!("EmptyClipboard failed: {e}")))?;

            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
                .map_err(|e| HostError::Control(format!("GlobalAlloc failed: {e}")))?;
            let ptr = GlobalLock(hmem) as *mut u16;
            if ptr.is_null() {
                let _ = GlobalFree(Some(hmem));
                return Err(HostError::Control("GlobalLock returned null".into()));
            }
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
            let _ = GlobalUnlock(hmem);

            if let Err(e) = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0))) {
                let _ = GlobalFree(Some(hmem));
                return Err(HostError::Control(format!("SetClipboardData failed: {e}")));
            }
        }
        Ok(())
    }

    pub fn read_unicode_clipboard() -> Result<ClipboardRead, HostError> {
        unsafe {
            if let Err(err) = open_clipboard_with_retry() {
                tracing::debug!(%err, "OpenClipboard failed after retries");
                return Ok(ClipboardRead::OpenFailed);
            }
            let _guard = ClipboardGuard;
            let Ok(handle) = GetClipboardData(CF_UNICODETEXT.0 as u32) else {
                return Ok(ClipboardRead::Empty);
            };
            if handle.is_invalid() || handle.0.is_null() {
                return Ok(ClipboardRead::Empty);
            }
            let hglobal = HGLOBAL(handle.0);
            let max_bytes = GlobalSize(hglobal);
            if max_bytes < 2 {
                return Ok(ClipboardRead::Empty);
            }
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return Ok(ClipboardRead::OpenFailed);
            }
            let scan_u16 =
                bounded_utf16_scan_len(max_bytes / 2, core_proto::frame::MAX_CLIPBOARD_LEN);
            let slice = std::slice::from_raw_parts(ptr, scan_u16);
            let decoded = decode_bounded_utf16_clipboard(slice);
            let _ = GlobalUnlock(hglobal);
            Ok(match decoded {
                Some(text) => ClipboardRead::Text(text),
                None => ClipboardRead::Empty,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_anti_loop_suppresses_duplicates_and_empty_noop() {
        let mut h = ClipboardHandler::new(true);
        assert!(!h
            .apply_remote(&ClipboardSync {
                seq_hash: 1,
                text: String::new()
            })
            .unwrap());

        let msg = ClipboardSync {
            seq_hash: 0x1122,
            text: "hello world".into(),
        };
        assert!(h.apply_remote(&msg).unwrap());
        // Duplicate seq_hash suppressed
        assert!(!h.apply_remote(&msg).unwrap());
        // Echo with computed content hash also suppressed
        let echo_hash = ClipboardHandler::compute_seq_hash("hello world");
        assert!(!h
            .apply_remote(&ClipboardSync {
                seq_hash: echo_hash,
                text: "hello world".into(),
            })
            .unwrap());
    }

    #[test]
    fn apply_remote_does_not_update_dedup_state_on_write_failure() {
        let mut h = ClipboardHandler::new(true);
        let msg = ClipboardSync {
            seq_hash: 1,
            text: "retry me".into(),
        };
        let first = h
            .apply_remote_with(&msg, |_| Err(HostError::Control("locked".into())))
            .unwrap();
        assert!(!first);
        assert_eq!(h.current_text(), "");
        assert_eq!(h.last_synced_wire_seq, None);
        assert_eq!(h.last_synced_hash, None);

        // Retry with the exact same wire seq and text succeeds once clipboard unlocks.
        let second = h.apply_remote_with(&msg, |_| Ok(())).unwrap();
        assert!(second);
        assert_eq!(h.current_text(), "retry me");
        assert_eq!(h.last_synced_wire_seq, Some(1));
    }

    #[test]
    fn poll_local_change_does_not_advance_seq_on_open_failure() {
        let mut h = ClipboardHandler::new(true);
        h.last_os_seq_num = 10;

        let failed = h
            .poll_local_change_with(11, || Ok(ClipboardRead::OpenFailed))
            .unwrap();
        assert!(failed.is_none());
        assert_eq!(h.last_os_seq_num, 10);

        let succeeded = h
            .poll_local_change_with(11, || Ok(ClipboardRead::Text("copied".into())))
            .unwrap()
            .expect("should emit local copy after retry succeeds");
        assert_eq!(succeeded.text, "copied");
        assert_eq!(h.last_os_seq_num, 11);

        // Empty clipboard (e.g. non-text image) advances seq so we do not spin.
        let empty = h
            .poll_local_change_with(12, || Ok(ClipboardRead::Empty))
            .unwrap();
        assert!(empty.is_none());
        assert_eq!(h.last_os_seq_num, 12);
    }

    #[test]
    fn reset_session_cache_clears_wire_seq_for_reconnect() {
        let mut h = ClipboardHandler::new(true);
        let first = ClipboardSync {
            seq_hash: 1,
            text: "session-a".into(),
        };
        assert!(h.apply_remote(&first).unwrap());
        let same_seq_new_text = ClipboardSync {
            seq_hash: 1,
            text: "session-b".into(),
        };
        assert!(!h.apply_remote(&same_seq_new_text).unwrap());

        h.reset_session_cache();
        assert_eq!(h.last_synced_wire_seq, None);
        assert!(h.apply_remote(&same_seq_new_text).unwrap());
        assert_eq!(h.current_text(), "session-b");
    }

    #[test]
    fn bounded_utf16_decode_caps_oversized_buffers_and_preserves_valid_text() {
        let max_len = core_proto::frame::MAX_CLIPBOARD_LEN;
        assert_eq!(bounded_utf16_scan_len(max_len * 4, max_len), max_len + 1);

        let oversized = vec![b'a' as u16; max_len + 2];
        assert_eq!(decode_bounded_utf16_clipboard(&oversized), None);

        let mut exact_with_nul = vec![b'x' as u16; max_len];
        exact_with_nul.push(0);
        let decoded = decode_bounded_utf16_clipboard(&exact_with_nul).unwrap();
        assert_eq!(decoded.len(), max_len);

        let nul_terminated = [b'h' as u16, b'i' as u16, 0, b'z' as u16];
        assert_eq!(
            decode_bounded_utf16_clipboard(&nul_terminated).as_deref(),
            Some("hi")
        );
        assert_eq!(decode_bounded_utf16_clipboard(&[0]), None);
    }
}
