use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use super::diag;

static MF_STARTED: AtomicBool = AtomicBool::new(false);
static DETECTED_GPU_VENDOR_ID: AtomicUsize = AtomicUsize::new(0);

pub fn record_detected_gpu_vendor(vendor_id: u32) {
    if vendor_id != 0 {
        DETECTED_GPU_VENDOR_ID.store(vendor_id as usize, Ordering::Relaxed);
    }
}

pub fn detected_gpu_vendor_id() -> u32 {
    DETECTED_GPU_VENDOR_ID.load(Ordering::Relaxed) as u32
}

#[cfg(windows)]
static MF_GUARD: Mutex<()> = Mutex::new(());

#[cfg(not(windows))]
static _MF_GUARD_UNUSED: Mutex<()> = Mutex::new(());

#[cfg(windows)]
struct ComThreadGuard(bool);

#[cfg(windows)]
impl Drop for ComThreadGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
            self.0 = false;
        }
    }
}

#[cfg(windows)]
thread_local! {
    static THREAD_COM_GUARD: std::cell::RefCell<Option<ComThreadGuard>> = const { std::cell::RefCell::new(None) };
}

#[cfg(windows)]
pub fn ensure_mf_initialized() -> Result<(), String> {
    use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    THREAD_COM_GUARD.with(|cell| {
        if cell.borrow().is_none() {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let should_uninit = hr.is_ok();
            *cell.borrow_mut() = Some(ComThreadGuard(should_uninit));
        }
    });
    if MF_STARTED.load(Ordering::Acquire) {
        return Ok(());
    }
    let _guard = match MF_GUARD.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if MF_STARTED.load(Ordering::Acquire) {
        return Ok(());
    }
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| {
            let err_str = format!("MFStartup failed: {e}");
            diag::log_line("MF_ERROR", &err_str);
            err_str
        })?;
    }
    MF_STARTED.store(true, Ordering::Release);
    diag::log_line("MF_LIFECYCLE", "MFStartup initialized once for process");
    Ok(())
}

#[cfg(not(windows))]
pub fn ensure_mf_initialized() -> Result<(), String> {
    let _ = &MF_STARTED;
    let _ = &_MF_GUARD_UNUSED;
    Ok(())
}

#[cfg(windows)]
pub fn shutdown_media_foundation() {
    use windows::Win32::Media::MediaFoundation::MFShutdown;
    let _guard = match MF_GUARD.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if MF_STARTED.swap(false, Ordering::AcqRel) {
        unsafe {
            let _ = MFShutdown();
        }
        diag::log_line("MF_LIFECYCLE", "MFShutdown completed for process");
    }
}

#[cfg(not(windows))]
pub fn shutdown_media_foundation() {}

