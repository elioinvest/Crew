//! Whether Crew runs at Low integrity. Windows starts a program at the lower of its parent's level and
//! the mandatory label on its .exe, and a file inherits a Low label from a folder that has one (some
//! sandboxing tools label project folders so). Crew at Low can't write to the user's folders, so it
//! says so at start, with the fix.

use std::path::PathBuf;

/// The folder Crew runs from, when Crew runs at Low integrity (or below).
pub fn low_integrity_folder() -> Option<PathBuf> {
    if level()? > 0x1000 {
        return None;
    }
    std::env::current_exe().ok()?.parent().map(PathBuf::from)
}

/// The process's integrity level RID: 0x1000 Low, 0x2000 Medium, 0x3000 High.
fn level() -> Option<u32> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut size = 0u32;
        let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut size);
        let mut buf = vec![0u8; size as usize];
        let got = GetTokenInformation(token, TokenIntegrityLevel, Some(buf.as_mut_ptr().cast()), size, &mut size);
        let _ = CloseHandle(token);
        got.ok()?;
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        Some(*GetSidSubAuthority(sid, u32::from(count).checked_sub(1)?))
    }
}
