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

    pub fn compute_seq_hash(text: &str) -> u64 {
        hash_frame_bytes(text.as_bytes())
    }

    /// Applies a `CLIPBOARD_SYNC` received from the remote client.
    /// Returns `Ok(false)` if suppressed as a duplicate or echo loop.
    pub fn apply_remote(&mut self, sync: &ClipboardSync) -> Result<bool, HostError> {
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

        self.last_synced_hash = Some(content_hash);
        self.last_synced_wire_seq = Some(sync.seq_hash);
        self.current_text = sync.text.clone();

        if !self.dry_run {
            #[cfg(windows)]
            {
                if let Err(err) = win_impl::write_unicode_clipboard(&sync.text) {
                    tracing::debug!(%err, "Win32 SetClipboardData failed");
                } else {
                    self.last_os_seq_num = Self::os_sequence_number(false);
                }
            }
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
            if seq == self.last_os_seq_num {
                return Ok(None);
            }
            self.last_os_seq_num = seq;
            let Some(text) = win_impl::read_unicode_clipboard()? else {
                return Ok(None);
            };
            Ok(self.on_local_clipboard_text(&text))
        }
        #[cfg(not(windows))]
        {
            Ok(None)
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

#[cfg(windows)]
mod win_impl {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    use super::*;

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    pub fn write_unicode_clipboard(text: &str) -> Result<(), HostError> {
        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        utf16.push(0);
        let byte_len = utf16.len() * 2;

        unsafe {
            OpenClipboard(None)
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

    pub fn read_unicode_clipboard() -> Result<Option<String>, HostError> {
        unsafe {
            if OpenClipboard(None).is_err() {
                return Ok(None);
            }
            let _guard = ClipboardGuard;
            let Ok(handle) = GetClipboardData(CF_UNICODETEXT.0 as u32) else {
                return Ok(None);
            };
            if handle.is_invalid() || handle.0.is_null() {
                return Ok(None);
            }
            let hglobal = HGLOBAL(handle.0);
            let max_bytes = GlobalSize(hglobal);
            if max_bytes < 2 {
                return Ok(None);
            }
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return Ok(None);
            }
            let max_u16 = max_bytes / 2;
            let slice = std::slice::from_raw_parts(ptr, max_u16);
            let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(max_u16);
            let text = String::from_utf16_lossy(&slice[..nul_pos]);
            let _ = GlobalUnlock(hglobal);
            Ok(Some(text))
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
}
