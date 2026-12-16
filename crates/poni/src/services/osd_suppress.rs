//! Interception of media and brightness keys to replace Windows default OSDs.
//!
//! Rule 2: Transient state only. Dropping this service unhooks cleanly.
//! Rule 3: Graceful UIPI handling. If the foreground window is elevated,
//! keys pass through to CallNextHookEx without flickering or hanging.

use crate::services::audio::AudioControl;
use crate::services::brightness::BrightnessControl;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HINSTANCE, INVALID_HANDLE_VALUE, LPARAM, LRESULT, WPARAM};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetWindowThreadProcessId, SetWindowsHookExW,
    UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

// Virtual key codes for brightness up/down used on some keyboard drivers
const VK_BRIGHTNESS_DOWN: u32 = 0xD8;
const VK_BRIGHTNESS_UP: u32 = 0xD9;

static SUPPRESS_VOLUME: AtomicBool = AtomicBool::new(false);
static SUPPRESS_BRIGHTNESS: AtomicBool = AtomicBool::new(false);

static GLOBAL_HOOK: Mutex<Option<isize>> = Mutex::new(None);
static DISPATCH: Mutex<Option<OsdDispatch>> = Mutex::new(None);

struct OsdDispatch {
    audio: Option<AudioControl>,
    brightness: Option<BrightnessControl>,
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != HANDLE::default() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InterceptAction {
    VolumeUp,
    VolumeDown,
    VolumeMute,
    BrightnessUp,
    BrightnessDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyAction {
    PassThrough,
    Swallow(InterceptAction),
}

pub(crate) fn classify_key(
    vk: u32,
    suppress_vol: bool,
    suppress_bri: bool,
    elevated: bool,
) -> KeyAction {
    if elevated {
        return KeyAction::PassThrough;
    }
    if suppress_vol {
        if vk == VK_VOLUME_UP.0 as u32 {
            return KeyAction::Swallow(InterceptAction::VolumeUp);
        }
        if vk == VK_VOLUME_DOWN.0 as u32 {
            return KeyAction::Swallow(InterceptAction::VolumeDown);
        }
        if vk == VK_VOLUME_MUTE.0 as u32 {
            return KeyAction::Swallow(InterceptAction::VolumeMute);
        }
    }
    if suppress_bri {
        if vk == VK_BRIGHTNESS_UP {
            return KeyAction::Swallow(InterceptAction::BrightnessUp);
        }
        if vk == VK_BRIGHTNESS_DOWN {
            return KeyAction::Swallow(InterceptAction::BrightnessDown);
        }
    }
    KeyAction::PassThrough
}

pub struct OsdSuppressService {
    _hook: HHOOK,
}

impl OsdSuppressService {
    pub fn start(
        audio: Option<AudioControl>,
        brightness: Option<BrightnessControl>,
        suppress_volume: bool,
        suppress_brightness: bool,
    ) -> Option<Self> {
        SUPPRESS_VOLUME.store(suppress_volume, Ordering::Relaxed);
        SUPPRESS_BRIGHTNESS.store(suppress_brightness, Ordering::Relaxed);

        if let Ok(mut d) = DISPATCH.lock() {
            *d = Some(OsdDispatch { audio, brightness });
        }

        unsafe {
            let hook = SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(low_level_keyboard_proc),
                HINSTANCE::default(),
                0,
            ).ok()?;

            if let Ok(mut g_hook) = GLOBAL_HOOK.lock() {
                *g_hook = Some(hook.0 as isize);
            }

            Some(Self { _hook: hook })
        }
    }

    pub fn set_suppress_volume(&self, enable: bool) {
        SUPPRESS_VOLUME.store(enable, Ordering::Relaxed);
    }

    pub fn set_suppress_brightness(&self, enable: bool) {
        SUPPRESS_BRIGHTNESS.store(enable, Ordering::Relaxed);
    }
}

impl Drop for OsdSuppressService {
    fn drop(&mut self) {
        unsafe {
            if let Ok(mut g_hook) = GLOBAL_HOOK.lock() {
                if let Some(h) = g_hook.take() {
                    let _ = UnhookWindowsHookEx(HHOOK(h as *mut core::ffi::c_void));
                }
            }
            if let Ok(mut d) = DISPATCH.lock() {
                *d = None;
            }
        }
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if n_code >= 0 && (w_param.0 as u32 == WM_KEYDOWN || w_param.0 as u32 == WM_SYSKEYDOWN) {
        let kb = &*(l_param.0 as *const KBDLLHOOKSTRUCT);
        let suppress_vol = SUPPRESS_VOLUME.load(Ordering::Relaxed);
        let suppress_bri = SUPPRESS_BRIGHTNESS.load(Ordering::Relaxed);

        // Quick pre-filter avoids calling GetForegroundWindow/OpenProcess on normal keys.
        let candidate = classify_key(kb.vkCode, suppress_vol, suppress_bri, false);
        if let KeyAction::Swallow(action) = candidate {
            if !is_foreground_elevated() {
                if let Ok(guard) = DISPATCH.try_lock() {
                    if let Some(d) = guard.as_ref() {
                        match action {
                            InterceptAction::VolumeUp => {
                                if let Some(a) = &d.audio {
                                    a.step_volume(true);
                                }
                            }
                            InterceptAction::VolumeDown => {
                                if let Some(a) = &d.audio {
                                    a.step_volume(false);
                                }
                            }
                            InterceptAction::VolumeMute => {
                                if let Some(a) = &d.audio {
                                    a.toggle_mute();
                                }
                            }
                            InterceptAction::BrightnessUp => {
                                if let Some(b) = &d.brightness {
                                    b.step(0.05);
                                }
                            }
                            InterceptAction::BrightnessDown => {
                                if let Some(b) = &d.brightness {
                                    b.step(-0.05);
                                }
                            }
                        }
                    }
                }
                // Return 1 to swallow key so Windows native OSD does not render
                return LRESULT(1);
            }
        }
    }

    CallNextHookEx(HHOOK::default(), n_code, w_param, l_param)
}

/// Rule 3: Inspect whether foreground process is running with elevated privileges.
fn is_foreground_elevated() -> bool {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return false;
        }
        if let Ok(raw_proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let proc_handle = OwnedHandle(raw_proc);
            let mut raw_token = HANDLE::default();
            if OpenProcessToken(proc_handle.0, TOKEN_QUERY, &mut raw_token).is_ok() {
                let token = OwnedHandle(raw_token);
                let mut elevation = TOKEN_ELEVATION::default();
                let mut size = 0u32;
                if GetTokenInformation(
                    token.0,
                    TokenElevation,
                    Some(&mut elevation as *mut _ as *mut _),
                    std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                    &mut size,
                )
                .is_ok()
                {
                    return elevation.TokenIsElevated != 0;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows::Win32::System::Threading::{CreateEventW, SetEvent};

    #[test]
    fn test_owned_handle_closes_valid_and_ignores_invalid() {
        let ev = unsafe { CreateEventW(None, true, false, None) }.unwrap();
        {
            let guard = OwnedHandle(ev);
            assert!(unsafe { SetEvent(guard.0) }.is_ok());
        }
        // Setelah guard di-drop, handle sudah ditutup sehingga SetEvent harus gagal.
        assert!(unsafe { SetEvent(ev) }.is_err(), "OwnedHandle harus memanggil CloseHandle saat drop");

        // Null dan INVALID_HANDLE_VALUE tidak boleh panic saat drop.
        drop(OwnedHandle(windows::Win32::Foundation::HANDLE::default()));
        drop(OwnedHandle(INVALID_HANDLE_VALUE));
    }

    #[test]
    fn test_classify_key_decision_table() {
        let v_up = VK_VOLUME_UP.0 as u32;
        let v_dn = VK_VOLUME_DOWN.0 as u32;
        let v_mt = VK_VOLUME_MUTE.0 as u32;
        let b_up = VK_BRIGHTNESS_UP;
        let b_dn = VK_BRIGHTNESS_DOWN;
        let other = 0x41u32; // 'A'

        // Tombol biasa selalu PassThrough
        assert_eq!(classify_key(other, true, true, false), KeyAction::PassThrough);
        // Elevated window selalu PassThrough (Rule 3 UIPI)
        for vk in [v_up, v_dn, v_mt, b_up, b_dn] {
            assert_eq!(classify_key(vk, true, true, true), KeyAction::PassThrough);
        }
        // Flag off -> PassThrough
        assert_eq!(classify_key(v_up, false, true, false), KeyAction::PassThrough);
        assert_eq!(classify_key(v_dn, false, true, false), KeyAction::PassThrough);
        assert_eq!(classify_key(v_mt, false, true, false), KeyAction::PassThrough);
        assert_eq!(classify_key(b_up, true, false, false), KeyAction::PassThrough);
        assert_eq!(classify_key(b_dn, true, false, false), KeyAction::PassThrough);

        // Flag on & non-elevated -> Swallow(Action)
        assert_eq!(classify_key(v_up, true, false, false), KeyAction::Swallow(InterceptAction::VolumeUp));
        assert_eq!(classify_key(v_dn, true, false, false), KeyAction::Swallow(InterceptAction::VolumeDown));
        assert_eq!(classify_key(v_mt, true, false, false), KeyAction::Swallow(InterceptAction::VolumeMute));
        assert_eq!(classify_key(b_up, false, true, false), KeyAction::Swallow(InterceptAction::BrightnessUp));
        assert_eq!(classify_key(b_dn, false, true, false), KeyAction::Swallow(InterceptAction::BrightnessDown));
    }
}
