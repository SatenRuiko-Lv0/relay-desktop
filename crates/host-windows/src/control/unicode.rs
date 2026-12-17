use core_proto::frame::MAX_UNICODE_TEXT_LEN;

use crate::error::HostError;

pub struct UnicodeImeHandler {
    dry_run: bool,
}

impl UnicodeImeHandler {
    pub fn new(dry_run: bool) -> Self {
        Self { dry_run }
    }

    pub fn handle_unicode_text(&self, text: &str) -> Result<(), HostError> {
        if text.is_empty() {
            return Ok(());
        }
        if text.len() > MAX_UNICODE_TEXT_LEN {
            return Err(HostError::Control(format!(
                "unicode text byte length {} exceeds {MAX_UNICODE_TEXT_LEN}",
                text.len()
            )));
        }
        if self.dry_run {
            return Ok(());
        }
        #[cfg(windows)]
        {
            if crate::system_ops::is_target_window_elevated(None)
                && crate::system_ops::forward_service_input(
                    &crate::system_ops::ServiceRequest::UnicodeText {
                        text: text.to_owned(),
                    },
                )
                .is_ok()
            {
                return Ok(());
            }
            win_impl::send_unicode_utf16(text)?;
        }
        Ok(())
    }
}

#[cfg(windows)]
mod win_impl {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, VIRTUAL_KEY,
    };

    use super::*;

    pub fn send_unicode_utf16(text: &str) -> Result<(), HostError> {
        let mut inputs = Vec::with_capacity(text.len() * 2);
        for code_unit in text.encode_utf16() {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: code_unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            let err = std::io::Error::last_os_error();
            tracing::debug!(%err, "KEYEVENTF_UNICODE SendInput returned 0");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_ime_handles_empty_cjk_and_surrogate_pairs_safely() {
        let h = UnicodeImeHandler::new(true);
        assert!(h.handle_unicode_text("").is_ok());
        assert!(h.handle_unicode_text("中文输入测试🚀").is_ok());
        let oversized = "a".repeat(MAX_UNICODE_TEXT_LEN + 1);
        assert!(h.handle_unicode_text(&oversized).is_err());
    }
}
