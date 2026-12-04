//! Launch-at-login for a per-user, unpacked exe.
//!
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` is the one place that
//! needs neither elevation nor an installer: a single string value whose data
//! is a command line the shell runs at sign-in. It is written through advapi32
//! directly rather than by shelling out to `reg.exe` — a GUI app that spawns a
//! console program flashes a window, and on a machine with an application
//! control policy it may not be allowed to spawn one at all.

use std::path::PathBuf;

/// The switch the startup path looks for. Anything else and the window opens
/// normally.
pub const MINIMIZED_FLAG: &str = "--minimized";

/// The exe that will be started. `current_exe` resolves the real path, so a
/// copy launched from a shortcut still registers the binary, not the link.
pub fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("librus-front.exe"))
}

/// Was this process started by the login hook in the background?
pub fn launched_minimized() -> bool {
    std::env::args().any(|a| a == MINIMIZED_FLAG)
}

#[cfg(windows)]
mod imp {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
    };

    const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "LibrusDesktop";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Opens the Run key with the rights the caller needs. `KEY_QUERY_VALUE`
    /// alone is enough to read; writes need `KEY_SET_VALUE`, and asking for it
    /// when only reading is what makes a locked-down key fail to even open.
    fn open(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Option<HKEY> {
        let sub = wide(RUN_SUBKEY);
        let mut key = HKEY::default();
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr()), None, access, &mut key) };
        (status == ERROR_SUCCESS).then_some(key)
    }

    fn value_exists(value: &str) -> bool {
        let Some(key) = open(KEY_QUERY_VALUE) else {
            return false;
        };
        let name = wide(value);
        let status =
            unsafe { RegQueryValueExW(key, PCWSTR(name.as_ptr()), None, None, None, None) };
        unsafe { let _ = RegCloseKey(key); }
        // A missing value is the normal "off" case, not an error worth logging.
        status == ERROR_SUCCESS
    }

    pub fn is_enabled() -> bool {
        value_exists(VALUE_NAME)
    }

    #[cfg(test)]
    fn read_value(value: &str) -> Option<String> {
        let key = open(KEY_QUERY_VALUE)?;
        let name = wide(value);
        let mut buf = vec![0u8; 1024];
        let mut len = buf.len() as u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                None,
                Some(buf.as_mut_ptr()),
                Some(&mut len),
            )
        };
        unsafe { let _ = RegCloseKey(key); }
        if status != ERROR_SUCCESS {
            return None;
        }
        let wide: Vec<u16> = buf[..len as usize]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|c| *c != 0)
            .collect();
        Some(String::from_utf16_lossy(&wide))
    }

    pub fn set_enabled(enabled: bool, minimized: bool) -> bool {
        write_value(VALUE_NAME, enabled, minimized)
    }

    /// The whole write path, parameterised by value name so a test can use a
    /// throwaway one instead of the real entry.
    fn write_value(value: &str, enabled: bool, minimized: bool) -> bool {
        let Some(key) = open(KEY_QUERY_VALUE | KEY_SET_VALUE) else {
            log::warn!("autostart: could not open the Run key for writing");
            return false;
        };
        let name = wide(value);

        if !enabled {
            let status = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
            unsafe { let _ = RegCloseKey(key); }
            log::info!("autostart: delete -> {:?}", status);
            // ERROR_FILE_NOT_FOUND means it was already gone, which is success.
            return status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND;
        }

        let exe = super::exe_path();
        let command = if minimized {
            format!("\"{}\" {}", exe.display(), super::MINIMIZED_FLAG)
        } else {
            format!("\"{}\"", exe.display())
        };

        // REG_SZ is UTF-16 including the terminating NUL, and the byte length
        // has to count that NUL — a string without it reads back truncated.
        let data = wide(&command);
        let bytes: Vec<u8> = data.iter().flat_map(|u| u.to_le_bytes()).collect();
        let status =
            unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&bytes)) };
        unsafe { let _ = RegCloseKey(key); }
        log::info!("autostart: wrote {command:?} -> {:?}", status);
        status == ERROR_SUCCESS
    }

    #[cfg(test)]
    mod tests {
        use super::*;


        // One value name per test: the harness runs these in parallel and two
        // tests sharing a name would overwrite each other's fixture.
        const PROBE_A: &str = "LibrusDesktopSelfTestA";
        const PROBE_B: &str = "LibrusDesktopSelfTestB";

        #[test]
        fn round_trip_writes_and_removes() {
            assert!(write_value(PROBE_A, true, false), "write failed");
            assert!(value_exists(PROBE_A), "value not found after write");

            assert!(write_value(PROBE_A, false, false), "delete failed");
            assert!(!value_exists(PROBE_A), "value still there after delete");

            // Deleting an absent value is success, not an error: the switch
            // asks for "off" and "off" is what it gets either way.
            assert!(write_value(PROBE_A, false, false), "second delete failed");
        }

        #[test]
        fn minimized_lands_in_the_command_line() {
            assert!(write_value(PROBE_B, true, true));
            let read = read_value(PROBE_B).unwrap_or_default();
            assert!(read.contains(super::super::MINIMIZED_FLAG), "flag missing: {read:?}");
            assert!(read.contains("librus"), "path missing: {read:?}");
            let _ = write_value(PROBE_B, false, false);
        }
    }
}

#[cfg(windows)]
pub use imp::{is_enabled, set_enabled};

#[cfg(not(windows))]
pub fn is_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_enabled(_enabled: bool, _minimized: bool) -> bool {
    false
}
