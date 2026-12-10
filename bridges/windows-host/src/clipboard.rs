//! Windows clipboard writes for an authenticated remote session.

#[cfg(any(windows, test))]
const MAX_TEXT_BYTES: usize = 65_536;

#[cfg(any(windows, test))]
fn encode_text(text: &str) -> Result<Vec<u16>, String> {
    if text.len() > MAX_TEXT_BYTES || text.contains('\0') {
        return Err("clipboard text is too large or contains a NUL character".into());
    }
    Ok(text.encode_utf16().chain(std::iter::once(0)).collect())
}

#[cfg(windows)]
pub struct ClipboardOwner(windows::Win32::Foundation::HWND);

#[cfg(windows)]
impl ClipboardOwner {
    pub fn new() -> Result<Self, String> {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, WINDOW_EX_STYLE, WINDOW_STYLE,
        };
        // EmptyClipboard requires an owner window belonging to this process;
        // a hidden built-in STATIC window avoids taking ownership from another app.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("STATIC"),
                windows::core::w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        }
        .map_err(|error| format!("cannot create clipboard owner: {error}"))?;
        Ok(Self(hwnd))
    }

    pub fn set_text(&self, text: &str) -> Result<(), String> {
        use windows::Win32::Foundation::{
            GetLastError, GlobalFree, HANDLE, HGLOBAL, SetLastError, WIN32_ERROR,
        };
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
        };
        use windows::Win32::System::Ole::CF_UNICODETEXT;

        struct GlobalBuffer(Option<HGLOBAL>);
        impl Drop for GlobalBuffer {
            fn drop(&mut self) {
                if let Some(handle) = self.0.take() {
                    let _ = unsafe { GlobalFree(Some(handle)) };
                }
            }
        }
        struct ClipboardGuard;
        impl Drop for ClipboardGuard {
            fn drop(&mut self) {
                let _ = unsafe { CloseClipboard() };
            }
        }

        // Allocate and fill before opening or clearing the clipboard, so all
        // validation and allocation failures leave the previous contents intact.
        let text = encode_text(text)?;
        let bytes = text
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or("clipboard text is too large")?;
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }
            .map_err(|error| format!("cannot allocate clipboard data: {error}"))?;
        let mut buffer = GlobalBuffer(Some(handle));
        let destination = unsafe { GlobalLock(handle) } as *mut u16;
        if destination.is_null() {
            return Err(format!(
                "cannot lock clipboard data: {}",
                windows::core::Error::from_win32()
            ));
        }
        unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), destination, text.len()) };
        // A final successful unlock returns zero with NO_ERROR; other zero
        // results are failures and must not transfer a still-locked buffer.
        unsafe { SetLastError(WIN32_ERROR(0)) };
        if unsafe { GlobalUnlock(handle) }.is_err() {
            let code = unsafe { GetLastError() }.0;
            if code != 0 {
                return Err(format!("cannot unlock clipboard data: Win32 error {code}"));
            }
        }

        unsafe { OpenClipboard(Some(self.0)) }
            .map_err(|error| format!("cannot open clipboard: {error}"))?;
        let _clipboard = ClipboardGuard;
        unsafe { EmptyClipboard() }.map_err(|error| format!("cannot clear clipboard: {error}"))?;
        unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(handle.0))) }
            .map_err(|error| format!("cannot set clipboard data: {error}"))?;
        // Ownership transfers to the OS only after SetClipboardData succeeds.
        buffer.0 = None;
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_text_is_terminated_and_rejects_invalid_payloads() {
        assert_eq!(
            encode_text("你好😀").unwrap(),
            vec![0x4f60, 0x597d, 0xd83d, 0xde00, 0]
        );
        assert!(encode_text("a\0b").is_err());
        assert!(encode_text(&"a".repeat(MAX_TEXT_BYTES + 1)).is_err());
    }
}
