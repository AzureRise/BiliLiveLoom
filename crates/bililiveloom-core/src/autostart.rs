//! Per-user Windows autostart integration (HKCU Run).
//!
//! Only the current executable path is written under a dedicated value name.
//! No elevation, machine-wide key, service, or scheduled task is installed.

use std::path::Path;

pub const AUTOSTART_VALUE_NAME: &str = "BiliLiveLoom";
/// Pre-rename registry value. Removed whenever the new value is written or
/// cleared so an old `BiliLive-Tools-CPUI` entry cannot keep launching a stale exe.
pub const LEGACY_AUTOSTART_VALUE_NAME: &str = "BiliLiveToolsCPUI";
/// Command-line flag written to the autostart entry for silent sign-in launch.
pub const AUTOSTART_SILENT_ARG: &str = "--silent";

/// Command stored in the Run value: the executable path quoted for paths with spaces.
pub fn autostart_command(exe: &Path) -> String {
    autostart_command_for(exe, false)
}

/// Like [`autostart_command`], appending `--silent` when the app should start
/// hidden in the tray/background without showing or focusing the main window.
pub fn autostart_command_for(exe: &Path, silent: bool) -> String {
    if silent {
        format!("\"{}\" {AUTOSTART_SILENT_ARG}", exe.display())
    } else {
        format!("\"{}\"", exe.display())
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, REG_VALUE_TYPE,
    };

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open_run(access: u32) -> Result<HKEY, String> {
        let subkey = wide(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, access, &mut key) };
        if status == ERROR_SUCCESS {
            Ok(key)
        } else {
            Err(format!("无法打开当前用户启动项注册表键（错误 {status}）"))
        }
    }

    pub fn enabled(silent: bool) -> bool {
        let Ok(exe) = std::env::current_exe() else { return false; };
        let expected = autostart_command_for(&exe, silent);
        let Ok(key) = open_run(KEY_QUERY_VALUE) else { return false; };
        let name = wide(AUTOSTART_VALUE_NAME);
        let mut kind: REG_VALUE_TYPE = 0;
        let mut bytes: u32 = 0;
        let status = unsafe { RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), &mut kind, std::ptr::null_mut(), &mut bytes) };
        if status != ERROR_SUCCESS || kind != REG_SZ || bytes == 0 || bytes > 32 * 1024 {
            unsafe { RegCloseKey(key); }
            return false;
        }
        let mut data = vec![0u16; (bytes as usize + 1) / 2];
        let mut size = bytes;
        let status = unsafe { RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), &mut kind, data.as_mut_ptr() as *mut u8, &mut size) };
        unsafe { RegCloseKey(key); }
        if status != ERROR_SUCCESS || kind != REG_SZ {
            return false;
        }
        let len = (size as usize / 2).min(data.len());
        let value = String::from_utf16_lossy(&data[..len]);
        value.trim_end_matches('\0').eq_ignore_ascii_case(&expected)
    }

    pub fn set_enabled(enabled: bool, silent: bool) -> Result<(), String> {
        let key = open_run(KEY_SET_VALUE)?;
        let name = wide(AUTOSTART_VALUE_NAME);
        let result = if enabled {
            let exe = std::env::current_exe().map_err(|err| {
                unsafe { RegCloseKey(key); }
                format!("无法获取当前程序路径：{err}")
            })?;
            let command = autostart_command_for(&exe, silent);
            let data = wide(&command);
            let status = unsafe { RegSetValueExW(key, name.as_ptr(), 0, REG_SZ, data.as_ptr() as *const u8, (data.len() * 2) as u32) };
            if status == ERROR_SUCCESS { Ok(()) } else { Err(format!("写入开机自启失败（错误 {status}）")) }
        } else {
            let status = unsafe { RegDeleteValueW(key, name.as_ptr()) };
            if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND { Ok(()) } else { Err(format!("删除开机自启项失败（错误 {status}）")) }
        };
        if result.is_ok() {
            // Best-effort cleanup of the pre-BiliLiveLoom Run value so it does
            // not keep launching an old executable after rename/uninstall.
            let legacy = wide(LEGACY_AUTOSTART_VALUE_NAME);
            unsafe { RegDeleteValueW(key, legacy.as_ptr()); }
        }
        unsafe { RegCloseKey(key); }
        result
    }

    pub fn legacy_present() -> bool {
        let Ok(key) = open_run(KEY_QUERY_VALUE) else { return false; };
        let name = wide(LEGACY_AUTOSTART_VALUE_NAME);
        let mut kind: REG_VALUE_TYPE = 0;
        let mut bytes: u32 = 0;
        let status = unsafe { RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), &mut kind, std::ptr::null_mut(), &mut bytes) };
        unsafe { RegCloseKey(key); }
        status == ERROR_SUCCESS
    }
}

/// Whether the current executable is registered for this user's Windows sign-in.
/// Always false on other platforms.
pub fn enabled() -> bool {
    #[cfg(windows)]
    {
        // Either command (plain or --silent) means autostart is registered.
        win::enabled(false) || win::enabled(true) || win::legacy_present()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Register or remove the current executable from the per-user Windows Run key.
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    set_enabled_with_silent(enabled, false)
}

/// Register/remove the Run entry, using `--silent` when `silent` is true.
pub fn set_enabled_with_silent(enabled: bool, silent: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        win::set_enabled(enabled, silent)
    }
    #[cfg(not(windows))]
    {
        let _ = (enabled, silent);
        Err("开机自动启动目前仅支持 Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autostart_command_quotes_paths_with_spaces() {
        assert_eq!(autostart_command(Path::new("C:\\Program Files\\BiliLiveLoom\\BiliLiveLoom.exe")), "\"C:\\Program Files\\BiliLiveLoom\\BiliLiveLoom.exe\"");
        assert_eq!(autostart_command_for(Path::new("C:\\Program Files\\BiliLiveLoom\\BiliLiveLoom.exe"), true), "\"C:\\Program Files\\BiliLiveLoom\\BiliLiveLoom.exe\" --silent");
        assert_eq!(AUTOSTART_VALUE_NAME, "BiliLiveLoom");
        assert_eq!(LEGACY_AUTOSTART_VALUE_NAME, "BiliLiveToolsCPUI");
    }
}
