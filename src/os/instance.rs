use anyhow::{Context, Result};

#[cfg(windows)]
pub(crate) fn ensure_single_instance() -> Result<Option<SingleInstanceGuard>> {
    use windows::core::w;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, LPARAM, WPARAM,
    };
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        RegisterWindowMessageW, SendNotifyMessageW, HWND_BROADCAST,
    };

    let handle = unsafe { CreateMutexW(None, false, w!("Local\\AuraDock_SingleInstance")) }
        .context("CreateMutexW failed")?;

    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
            let wake_msg = RegisterWindowMessageW(w!("AuraDock_Wake"));
            if wake_msg != 0 {
                let _ = SendNotifyMessageW(HWND_BROADCAST, wake_msg, WPARAM(0), LPARAM(0));
            }
        }
        return Ok(None);
    }

    Ok(Some(SingleInstanceGuard(handle)))
}

#[cfg(windows)]
pub(crate) struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn ensure_single_instance() -> Result<Option<()>> {
    Ok(Some(()))
}
