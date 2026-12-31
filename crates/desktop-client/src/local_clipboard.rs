//! Replaceable local plain-text clipboard interface with strict validation and no stale cache
//! fallback.
//!
//! On macOS, talks directly to `NSPasteboard.generalPasteboard` via `objc2` so we get exact
//! `changeCount` tracking and can distinguish empty, image-only, NUL-containing, oversized, and
//! read-failed states without spawning `pbpaste` or truncating payloads.

use prismadesk_client_core::MAX_CLIPBOARD_PAYLOAD_BYTES;

/// Strict failure categories for local plain-text clipboard operations (never logs clipboard text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalClipboardError {
    Empty,
    ImageOnly,
    ContainsNul,
    Oversized { byte_len: usize, max_bytes: usize },
    ReadFailed(String),
    WriteFailed(String),
}

impl LocalClipboardError {
    pub fn user_message(&self) -> String {
        match self {
            Self::Empty => "本机剪贴板为空，未发送".to_owned(),
            Self::ImageOnly => "本机剪贴板仅包含图片（本期仅支持纯文本），未发送".to_owned(),
            Self::ContainsNul => "本机剪贴板文本包含不支持的空字符，未发送".to_owned(),
            Self::Oversized {
                byte_len,
                max_bytes,
            } => format!("本机剪贴板文本超过上限（{byte_len} / {max_bytes} 字节），未截断也未发送"),
            Self::ReadFailed(reason) => format!("读取本机剪贴板失败（{reason}），未发送旧内容"),
            Self::WriteFailed(reason) => format!("写入本机剪贴板失败（{reason}）"),
        }
    }
}

/// Validates plain text read from the local clipboard before dispatching it remotely.
pub fn validate_plain_text(text: String) -> Result<String, LocalClipboardError> {
    if text.is_empty() {
        return Err(LocalClipboardError::Empty);
    }
    if text.contains('\0') {
        return Err(LocalClipboardError::ContainsNul);
    }
    if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
        return Err(LocalClipboardError::Oversized {
            byte_len: text.len(),
            max_bytes: MAX_CLIPBOARD_PAYLOAD_BYTES,
        });
    }
    Ok(text)
}

/// Normalizes line endings to Windows `\r\n` while keeping spaces, tabs, blank lines, and Unicode.
pub fn normalize_for_windows(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push_str("\r\n");
            }
            '\n' => out.push_str("\r\n"),
            other => out.push(other),
        }
    }
    out
}

/// Normalizes line endings to macOS/POSIX `\n` while keeping spaces, tabs, blank lines, and Unicode.
pub fn normalize_for_macos(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Replaceable local clipboard interface used by UI actions, auto-sync, and tests.
pub trait LocalClipboardBackend {
    /// Returns the OS pasteboard change counter when available.
    fn change_count(&self) -> Option<i64>;
    /// Reads and validates current plain text without falling back to any cache.
    fn read_plain_text(&mut self) -> Result<String, LocalClipboardError>;
    /// Writes plain text and returns the resulting change counter when available.
    fn write_plain_text(&mut self, text: &str) -> Result<Option<i64>, LocalClipboardError>;
}

/// Real OS clipboard backend (`NSPasteboard` on macOS, Win32 clipboard on Windows).
pub struct SystemLocalClipboard;

impl Default for SystemLocalClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemLocalClipboard {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "macos")]
mod mac_pasteboard {
    use super::*;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2::{msg_send, rc::Retained};
    use objc2_foundation::{NSArray, NSString};

    fn general_pasteboard() -> Result<Retained<AnyObject>, LocalClipboardError> {
        let Some(cls) = AnyClass::get(c"NSPasteboard") else {
            return Err(LocalClipboardError::ReadFailed(
                "NSPasteboard class unavailable".into(),
            ));
        };
        let pb: Option<Retained<AnyObject>> = unsafe { msg_send![cls, generalPasteboard] };
        pb.ok_or_else(|| LocalClipboardError::ReadFailed("generalPasteboard returned nil".into()))
    }

    pub fn change_count() -> Option<i64> {
        let pb = general_pasteboard().ok()?;
        let count: isize = unsafe { msg_send![&*pb, changeCount] };
        Some(count as i64)
    }

    pub fn read_plain_text() -> Result<String, LocalClipboardError> {
        let pb = general_pasteboard()?;
        let ut_text = NSString::from_str("public.utf8-plain-text");
        let legacy_text = NSString::from_str("NSStringPboardType");

        let read_str: Option<Retained<NSString>> =
            unsafe { msg_send![&*pb, stringForType: &*ut_text] };
        if let Some(ns) = read_str {
            return validate_plain_text(ns.to_string());
        }
        let legacy: Option<Retained<NSString>> =
            unsafe { msg_send![&*pb, stringForType: &*legacy_text] };
        if let Some(ns) = legacy {
            return validate_plain_text(ns.to_string());
        }

        // Distinguish empty clipboard vs image-only clipboard accurately.
        let types: Option<Retained<NSArray<NSString>>> = unsafe { msg_send![&*pb, types] };
        let Some(types) = types else {
            return Err(LocalClipboardError::Empty);
        };
        if types.is_empty() {
            return Err(LocalClipboardError::Empty);
        }
        let has_image = types.iter().any(|t| {
            let s = t.to_string();
            s.contains("image") || s.contains("png") || s.contains("tiff") || s.contains("NSTIFF")
        });
        if has_image {
            Err(LocalClipboardError::ImageOnly)
        } else {
            Err(LocalClipboardError::Empty)
        }
    }

    pub fn write_plain_text(text: &str) -> Result<Option<i64>, LocalClipboardError> {
        let pb = general_pasteboard()?;
        let ut_text = NSString::from_str("public.utf8-plain-text");
        let payload = NSString::from_str(text);
        let _: isize = unsafe { msg_send![&*pb, clearContents] };
        let ok: bool = unsafe { msg_send![&*pb, setString: &*payload, forType: &*ut_text] };
        if !ok {
            return Err(LocalClipboardError::WriteFailed(
                "NSPasteboard setString returned false".into(),
            ));
        }
        let count: isize = unsafe { msg_send![&*pb, changeCount] };
        Ok(Some(count as i64))
    }
}

impl LocalClipboardBackend for SystemLocalClipboard {
    fn change_count(&self) -> Option<i64> {
        #[cfg(target_os = "macos")]
        {
            mac_pasteboard::change_count()
        }
        #[cfg(windows)]
        {
            // SAFETY: Win32 sequence query has no arguments or preconditions.
            unsafe {
                Some(i64::from(
                    windows::Win32::System::DataExchange::GetClipboardSequenceNumber(),
                ))
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            None
        }
    }

    fn read_plain_text(&mut self) -> Result<String, LocalClipboardError> {
        #[cfg(target_os = "macos")]
        {
            mac_pasteboard::read_plain_text()
        }
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::HGLOBAL;
            use windows::Win32::System::DataExchange::{
                CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
            };
            use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
            const CF_UNICODETEXT_FMT: u32 = 13;
            const CF_BITMAP_FMT: u32 = 2;
            const CF_DIB_FMT: u32 = 8;
            unsafe {
                if OpenClipboard(None).is_err() {
                    return Err(LocalClipboardError::ReadFailed("OpenClipboard busy".into()));
                }
                let result = if IsClipboardFormatAvailable(CF_UNICODETEXT_FMT).is_ok() {
                    match GetClipboardData(CF_UNICODETEXT_FMT) {
                        Ok(h) if !h.0.is_null() => {
                            let hg = HGLOBAL(h.0);
                            let raw_size = GlobalSize(hg);
                            if raw_size > MAX_CLIPBOARD_PAYLOAD_BYTES * 2 + 2 {
                                Err(LocalClipboardError::Oversized {
                                    byte_len: raw_size,
                                    max_bytes: MAX_CLIPBOARD_PAYLOAD_BYTES,
                                })
                            } else {
                                let ptr = GlobalLock(hg);
                                let parsed = if !ptr.is_null() && raw_size >= 2 {
                                    let slice =
                                        std::slice::from_raw_parts(ptr.cast::<u16>(), raw_size / 2);
                                    let len =
                                        slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                                    validate_plain_text(String::from_utf16_lossy(&slice[..len]))
                                } else {
                                    Err(LocalClipboardError::Empty)
                                };
                                if !ptr.is_null() {
                                    let _ = GlobalUnlock(hg);
                                }
                                parsed
                            }
                        }
                        _ => Err(LocalClipboardError::ReadFailed("GetClipboardData".into())),
                    }
                } else if IsClipboardFormatAvailable(CF_DIB_FMT).is_ok()
                    || IsClipboardFormatAvailable(CF_BITMAP_FMT).is_ok()
                {
                    Err(LocalClipboardError::ImageOnly)
                } else {
                    Err(LocalClipboardError::Empty)
                };
                let _ = CloseClipboard();
                result
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            Err(LocalClipboardError::ReadFailed(
                "unsupported platform".into(),
            ))
        }
    }

    fn write_plain_text(&mut self, text: &str) -> Result<Option<i64>, LocalClipboardError> {
        #[cfg(target_os = "macos")]
        {
            mac_pasteboard::write_plain_text(text)
        }
        #[cfg(windows)]
        {
            let mut mgr = prismadesk_host::clipboard_win::WinClipboardManager::new();
            mgr.write_payload(&prismadesk_proto::ClipboardPayload::PlainText(
                text.to_owned(),
            ))
            .map_err(|err| LocalClipboardError::WriteFailed(err.to_string()))?;
            Ok(Some(i64::from(mgr.current_sequence_number())))
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = text;
            Err(LocalClipboardError::WriteFailed(
                "unsupported platform".into(),
            ))
        }
    }
}

/// Deterministic in-memory clipboard fake used by unit tests (never touches OS clipboard).
#[cfg(test)]
#[derive(Debug)]
pub struct InMemoryClipboard {
    pub seq: i64,
    pub content: Result<String, LocalClipboardError>,
    pub write_error: Option<String>,
}

#[cfg(test)]
impl Default for InMemoryClipboard {
    fn default() -> Self {
        Self {
            seq: 0,
            content: Err(LocalClipboardError::Empty),
            write_error: None,
        }
    }
}

#[cfg(test)]
impl InMemoryClipboard {
    pub fn with_text(text: &str) -> Self {
        Self {
            seq: 1,
            content: Ok(text.to_owned()),
            write_error: None,
        }
    }

    pub fn set_text(&mut self, text: &str) {
        self.seq += 1;
        self.content = Ok(text.to_owned());
    }

    pub fn set_error(&mut self, err: LocalClipboardError) {
        self.seq += 1;
        self.content = Err(err);
    }
}

#[cfg(test)]
impl LocalClipboardBackend for InMemoryClipboard {
    fn change_count(&self) -> Option<i64> {
        Some(self.seq)
    }

    fn read_plain_text(&mut self) -> Result<String, LocalClipboardError> {
        match &self.content {
            Ok(s) => validate_plain_text(s.clone()),
            Err(err) => Err(err.clone()),
        }
    }

    fn write_plain_text(&mut self, text: &str) -> Result<Option<i64>, LocalClipboardError> {
        if let Some(err) = &self.write_error {
            return Err(LocalClipboardError::WriteFailed(err.clone()));
        }
        self.seq += 1;
        self.content = Ok(text.to_owned());
        Ok(Some(self.seq))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c4_validation_rejects_empty_image_nul_oversized_and_read_errors_without_fallback() {
        let mut clip = InMemoryClipboard::with_text("OLD");
        assert_eq!(clip.read_plain_text().unwrap(), "OLD");

        clip.set_text("");
        assert_eq!(clip.read_plain_text(), Err(LocalClipboardError::Empty));

        clip.set_error(LocalClipboardError::ImageOnly);
        assert_eq!(clip.read_plain_text(), Err(LocalClipboardError::ImageOnly));

        clip.set_text("a\0b");
        assert_eq!(
            clip.read_plain_text(),
            Err(LocalClipboardError::ContainsNul)
        );

        clip.set_text(&"x".repeat(MAX_CLIPBOARD_PAYLOAD_BYTES + 1));
        assert!(matches!(
            clip.read_plain_text(),
            Err(LocalClipboardError::Oversized { .. })
        ));

        clip.set_error(LocalClipboardError::ReadFailed("denied".into()));
        assert!(matches!(
            clip.read_plain_text(),
            Err(LocalClipboardError::ReadFailed(_))
        ));

        let rich = "  你好🌍\r\n第二行\t \r第三行\n  ";
        clip.set_text(rich);
        assert_eq!(clip.read_plain_text().unwrap(), rich);
        assert_eq!(
            normalize_for_windows(rich),
            "  你好🌍\r\n第二行\t \r\n第三行\r\n  "
        );
        assert_eq!(normalize_for_macos(rich), "  你好🌍\n第二行\t \n第三行\n  ");
    }
}
