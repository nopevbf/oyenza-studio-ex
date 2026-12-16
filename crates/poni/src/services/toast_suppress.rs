//! Toast notification banner suppression service.
//!
//! Suppresses floating banner toasts from Windows while keeping them
//! intact in Action Center / Notification Center history.
//!
//! Rule 2: Transient state only. Restores Windows notification settings on exit.

use std::sync::Mutex;

const WNF_SHEL_QUIET_HOURS_ACTIVE: u64 = 0xd83063ea3bc3035;

type NtUpdateWnfStateDataFn = unsafe extern "system" fn(
    state_name: *const u64,
    buffer: *const core::ffi::c_void,
    length: u32,
    type_id: *const core::ffi::c_void,
    explicit_scope: *const core::ffi::c_void,
    matching_change_stamp: u32,
    check_stamp: u32,
) -> i32;

type NtQueryWnfStateDataFn = unsafe extern "system" fn(
    state_name: *const u64,
    type_id: *const core::ffi::c_void,
    explicit_scope: *const core::ffi::c_void,
    change_stamp: *mut u32,
    buffer: *mut core::ffi::c_void,
    buffer_size: *mut u32,
) -> i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToastAction {
    NoOp,
    EnableCapture,
    EnableWith(u32),
    Restore(u32),
}

pub(crate) fn plan_toast_transition(
    active: bool,
    saved_initial: Option<u32>,
    enable: bool,
) -> ToastAction {
    match (active, enable) {
        (false, false) | (true, true) => ToastAction::NoOp,
        (false, true) => match saved_initial {
            Some(v) => ToastAction::EnableWith(v),
            None => ToastAction::EnableCapture,
        },
        (true, false) => ToastAction::Restore(saved_initial.unwrap_or(0)),
    }
}

#[derive(Default)]
struct ToastState {
    initial_dnd_state: Option<u32>,
    active: bool,
}

pub struct ToastSuppressService {
    state: Mutex<ToastState>,
}

impl ToastSuppressService {
    pub fn new(enable: bool) -> Self {
        let svc = Self {
            state: Mutex::new(ToastState::default()),
        };
        if enable {
            svc.set_suppress(true);
        }
        svc
    }

    pub fn set_suppress(&self, enable: bool) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match plan_toast_transition(s.active, s.initial_dnd_state, enable) {
            ToastAction::NoOp => {}
            ToastAction::EnableCapture => {
                let initial = query_quiet_hours().unwrap_or(0);
                s.initial_dnd_state = Some(initial);
                let _ = set_quiet_hours(1);
                s.active = true;
            }
            ToastAction::EnableWith(_) => {
                let _ = set_quiet_hours(1);
                s.active = true;
            }
            ToastAction::Restore(val) => {
                let _ = set_quiet_hours(val);
                s.active = false;
            }
        }
    }
}

impl Drop for ToastSuppressService {
    fn drop(&mut self) {
        self.set_suppress(false);
    }
}

unsafe fn ntdll_proc(name: windows::core::PCSTR) -> Option<unsafe extern "system" fn() -> isize> {
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
    GetProcAddress(ntdll, name)
}

fn set_quiet_hours(val: u32) -> Result<(), ()> {
    unsafe {
        if let Some(p) = ntdll_proc(windows::core::s!("NtUpdateWnfStateData")) {
            let nt_update: NtUpdateWnfStateDataFn = std::mem::transmute(p);
            let state = WNF_SHEL_QUIET_HOURS_ACTIVE;
            let data = val;
            let status = nt_update(
                &state,
                &data as *const _ as *const _,
                std::mem::size_of::<u32>() as u32,
                std::ptr::null(),
                std::ptr::null(),
                0,
                0,
            );
            if status >= 0 {
                return Ok(());
            }
        }
    }
    Err(())
}

fn query_quiet_hours() -> Result<u32, ()> {
    unsafe {
        if let Some(p) = ntdll_proc(windows::core::s!("NtQueryWnfStateData")) {
            let nt_query: NtQueryWnfStateDataFn = std::mem::transmute(p);
            let state = WNF_SHEL_QUIET_HOURS_ACTIVE;
            let mut stamp = 0u32;
            let mut data = 0u32;
            let mut size = std::mem::size_of::<u32>() as u32;
            let status = nt_query(
                &state,
                std::ptr::null(),
                std::ptr::null(),
                &mut stamp,
                &mut data as *mut _ as *mut _,
                &mut size,
            );
            if status >= 0 {
                return Ok(data);
            }
        }
    }
    Err(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_toast_suppress_state_transitions() {
        // Nonaktif -> nonaktif: tidak boleh menyentuh WNF Windows sama sekali
        assert_eq!(plan_toast_transition(false, None, false), ToastAction::NoOp);
        assert_eq!(plan_toast_transition(false, Some(0), false), ToastAction::NoOp);
        // Nonaktif -> aktif: baca status awal sekali lalu aktifkan quiet hours
        assert_eq!(plan_toast_transition(false, None, true), ToastAction::EnableCapture);
        assert_eq!(plan_toast_transition(false, Some(0), true), ToastAction::EnableWith(0));
        // Aktif -> aktif: idempoten NoOp
        assert_eq!(plan_toast_transition(true, Some(0), true), ToastAction::NoOp);
        // Aktif -> nonaktif: pulihkan state awal yang tersimpan
        assert_eq!(plan_toast_transition(true, Some(0), false), ToastAction::Restore(0));
        assert_eq!(plan_toast_transition(true, Some(2), false), ToastAction::Restore(2));
        assert_eq!(plan_toast_transition(true, None, false), ToastAction::Restore(0));
    }
}
