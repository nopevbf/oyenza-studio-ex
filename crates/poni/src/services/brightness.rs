//! Screen brightness control for laptop internal panels and external DDC/CI monitors.
//!
//! Rule 1 (Keep it light & Non-blocking):
//! DDC/CI calls over the I2C bus can be slow (50-200ms) on some external displays.
//! Hardware brightness requests coalesce into a single on-demand worker thread
//! that exits as soon as pending work drains, keeping 0 threads at rest.

use crate::events::{AppEvent, EventSink};
use poni_core::brightness::clamp_brightness;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::Result;
use windows::Win32::Devices::Display::{
    DestroyPhysicalMonitors, GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR,
    GetPhysicalMonitorsFromHMONITOR, SetMonitorBrightness, PHYSICAL_MONITOR,
};
use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};

#[derive(Default)]
struct BrightnessWork {
    worker_running: bool,
    read_req: bool,
    set_level: Option<f32>,
    pending_delta: f32,
}

impl BrightnessWork {
    fn push_read(&mut self) {
        self.read_req = true;
    }

    fn push_step(&mut self, delta: f32) {
        if delta.is_finite() {
            self.pending_delta += delta;
        }
    }

    fn push_set(&mut self, level: f32) {
        if level.is_finite() {
            self.set_level = Some(clamp_brightness(level));
            self.pending_delta = 0.0;
        }
    }

    fn has_target_update(&self) -> bool {
        self.set_level.is_some() || self.pending_delta != 0.0
    }

    fn take_target(&mut self, current: f32) -> Option<f32> {
        if let Some(base) = self.set_level.take() {
            let d = std::mem::take(&mut self.pending_delta);
            return Some(clamp_brightness(base + d));
        }
        if self.pending_delta != 0.0 {
            let d = std::mem::take(&mut self.pending_delta);
            return Some(clamp_brightness(current + d));
        }
        None
    }
}

struct BrightnessShared {
    sink: EventSink,
    cached_level: AtomicU32,
    initialized: AtomicBool,
    work: Mutex<BrightnessWork>,
}

#[derive(Clone)]
pub struct BrightnessControl {
    shared: Arc<BrightnessShared>,
}

impl BrightnessControl {
    pub fn read(&self) {
        enqueue(&self.shared, |w| w.push_read());
    }

    pub fn step(&self, delta: f32) {
        enqueue(&self.shared, |w| w.push_step(delta));
    }

    pub fn set(&self, level: f32) {
        enqueue(&self.shared, |w| w.push_set(level));
    }
}

pub struct BrightnessService {
    shared: Arc<BrightnessShared>,
}

impl BrightnessService {
    pub fn start(sink: EventSink) -> Result<Self> {
        let shared = Arc::new(BrightnessShared {
            sink,
            cached_level: AtomicU32::new((0.70_f32).to_bits()),
            initialized: AtomicBool::new(false),
            work: Mutex::new(BrightnessWork::default()),
        });
        Ok(Self { shared })
    }

    pub fn control(&self) -> BrightnessControl {
        BrightnessControl { shared: Arc::clone(&self.shared) }
    }

    #[allow(dead_code)]
    pub fn read(&self) {
        self.control().read();
    }

    #[allow(dead_code)]
    pub fn step(&self, delta: f32) {
        self.control().step(delta);
    }

    #[allow(dead_code)]
    pub fn set(&self, level: f32) {
        self.control().set(level);
    }

    #[cfg(test)]
    fn is_worker_running(&self) -> bool {
        self.shared.work.lock().unwrap_or_else(|e| e.into_inner()).worker_running
    }
}

fn enqueue(shared: &Arc<BrightnessShared>, f: impl FnOnce(&mut BrightnessWork)) {
    let spawn = {
        let mut w = shared.work.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut w);
        if w.worker_running {
            false
        } else {
            w.worker_running = true;
            true
        }
    };
    if spawn {
        let s = Arc::clone(shared);
        if std::thread::Builder::new()
            .name("poni-brightness".into())
            .spawn(move || worker_loop(s))
            .is_err()
        {
            shared.work.lock().unwrap_or_else(|e| e.into_inner()).worker_running = false;
        }
    }
}

fn worker_loop(shared: Arc<BrightnessShared>) {
    loop {
        let need_read = {
            let mut w = shared.work.lock().unwrap_or_else(|e| e.into_inner());
            let r = std::mem::take(&mut w.read_req);
            if !r && !w.has_target_update() {
                w.worker_running = false;
                return;
            }
            r
        };

        let monitors = collect_physical_monitors();
        let mut current = f32::from_bits(shared.cached_level.load(Ordering::Relaxed));
        if need_read || !shared.initialized.load(Ordering::Acquire) {
            if let Some(level) = read_from_monitors(&monitors) {
                current = level;
                shared.cached_level.store(level.to_bits(), Ordering::Relaxed);
            }
            shared.initialized.store(true, Ordering::Release);
        }

        let target = shared
            .work
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_target(current);

        let report_level = if let Some(t) = target {
            shared.cached_level.store(t.to_bits(), Ordering::Relaxed);
            shared.initialized.store(true, Ordering::Release);
            let _ = apply_to_monitors(&monitors, t);
            Some(t)
        } else if need_read {
            Some(current)
        } else {
            None
        };
        destroy_physical_monitors(monitors);

        if let Some(level) = report_level {
            shared.sink.send(AppEvent::Brightness { level });
        }
    }
}

fn read_from_monitors(monitors: &[PHYSICAL_MONITOR]) -> Option<f32> {
    for mon in monitors {
        let mut min = 0u32;
        let mut cur = 0u32;
        let mut max = 0u32;
        unsafe {
            if GetMonitorBrightness(mon.hPhysicalMonitor, &mut min, &mut cur, &mut max) != 0 && max > min {
                let level = (cur - min) as f32 / (max - min) as f32;
                return Some(clamp_brightness(level));
            }
        }
    }
    None
}

fn apply_to_monitors(monitors: &[PHYSICAL_MONITOR], level: f32) -> bool {
    let clamped = clamp_brightness(level);
    let mut success = false;
    for mon in monitors {
        let mut min = 0u32;
        let mut cur = 0u32;
        let mut max = 0u32;
        unsafe {
            if GetMonitorBrightness(mon.hPhysicalMonitor, &mut min, &mut cur, &mut max) != 0 && max >= min {
                let target_val = min + ((max - min) as f32 * clamped).round() as u32;
                if SetMonitorBrightness(mon.hPhysicalMonitor, target_val) != 0 {
                    success = true;
                }
            }
        }
    }
    success
}

struct MonitorCollector {
    monitors: Vec<PHYSICAL_MONITOR>,
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let collector = &mut *(lparam.0 as *mut MonitorCollector);
    let mut count = 0u32;
    if GetNumberOfPhysicalMonitorsFromHMONITOR(hmonitor, &mut count).is_ok() && count > 0 {
        let mut phys: Vec<PHYSICAL_MONITOR> = vec![PHYSICAL_MONITOR::default(); count as usize];
        if GetPhysicalMonitorsFromHMONITOR(hmonitor, &mut phys).is_ok() {
            collector.monitors.extend(phys);
        }
    }
    BOOL(1)
}

fn collect_physical_monitors() -> Vec<PHYSICAL_MONITOR> {
    let mut collector = MonitorCollector { monitors: Vec::new() };
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_monitor_proc),
            LPARAM(&mut collector as *mut MonitorCollector as isize),
        );
    }
    collector.monitors
}

fn destroy_physical_monitors(monitors: Vec<PHYSICAL_MONITOR>) {
    if !monitors.is_empty() {
        unsafe {
            let _ = DestroyPhysicalMonitors(&monitors);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_brightness_work_coalesces_and_clamps() {
        let mut w = BrightnessWork::default();
        assert_eq!(w.take_target(0.5), None);

        for _ in 0..20 {
            w.push_step(0.05);
        }
        assert_eq!(w.take_target(0.5), Some(1.0));
        assert_eq!(w.take_target(1.0), None);

        for _ in 0..30 {
            w.push_step(-0.05);
        }
        assert_eq!(w.take_target(1.0), Some(0.0));

        w.push_step(0.20);
        w.push_set(0.42);
        w.push_step(0.08);
        let got = w.take_target(0.10).unwrap();
        assert!((got - 0.50).abs() < 1e-5, "set lalu step harus terakumulasi: {got}");
    }

    #[test]
    fn test_brightness_service_starts_without_idle_thread() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let sink = EventSink::new(tx, crate::events::SendHwnd::new(windows::Win32::Foundation::HWND::default()));
        let svc = BrightnessService::start(sink).unwrap();
        assert!(!svc.is_worker_running());
    }
}
