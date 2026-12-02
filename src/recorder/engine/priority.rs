#[cfg(windows)]
pub fn set_low_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(not(windows))]
pub fn set_low_priority() {}

#[cfg(windows)]
pub fn set_background_priority() -> bool {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY, THREAD_PRIORITY_BELOW_NORMAL,
    };
    const THREAD_MODE_BACKGROUND_BEGIN_VAL: i32 = 0x0001_0000;
    unsafe {
        if SetThreadPriority(
            GetCurrentThread(),
            THREAD_PRIORITY(THREAD_MODE_BACKGROUND_BEGIN_VAL),
        )
        .is_ok()
        {
            return true;
        }
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    false
}

#[cfg(not(windows))]
pub fn set_background_priority() -> bool {
    false
}

#[cfg(windows)]
pub fn end_background_priority() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY};
    const THREAD_MODE_BACKGROUND_END_VAL: i32 = 0x0002_0000;
    unsafe {
        let _ = SetThreadPriority(
            GetCurrentThread(),
            THREAD_PRIORITY(THREAD_MODE_BACKGROUND_END_VAL),
        );
    }
}

#[cfg(not(windows))]
pub fn end_background_priority() {}

#[cfg(windows)]
struct AvrtThreadGuard(isize);

#[cfg(windows)]
impl Drop for AvrtThreadGuard {
    fn drop(&mut self) {
        #[link(name = "avrt")]
        extern "system" {
            fn AvRevertMmThreadCharacteristics(avrt_handle: isize) -> i32;
        }
        if self.0 != 0 {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(self.0);
            }
            self.0 = 0;
        }
    }
}

#[cfg(windows)]
thread_local! {
    static THREAD_AVRT_GUARD: std::cell::RefCell<Option<AvrtThreadGuard>> = const { std::cell::RefCell::new(None) };
}

#[cfg(windows)]
pub struct TimerPeriodGuard(u32);

#[cfg(windows)]
impl TimerPeriodGuard {
    pub fn new(ms: u32) -> Self {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(uperiod: u32) -> u32;
        }
        unsafe {
            let _ = timeBeginPeriod(ms);
        }
        Self(ms)
    }
}

#[cfg(windows)]
impl Drop for TimerPeriodGuard {
    fn drop(&mut self) {
        #[link(name = "winmm")]
        extern "system" {
            fn timeEndPeriod(uperiod: u32) -> u32;
        }
        unsafe {
            let _ = timeEndPeriod(self.0);
        }
    }
}

#[cfg(windows)]
pub fn opt_out_of_throttling() {
    #[repr(C)]
    struct ProcessPowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessInformation(
            hprocess: isize,
            process_information_class: i32,
            process_information: *const ProcessPowerThrottlingState,
            process_information_size: u32,
        ) -> i32;
    }
    const PROCESS_POWER_THROTTLING: i32 = 4;
    const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    const EXECUTION_SPEED: u32 = 0x1;
    const IGNORE_TIMER_RESOLUTION: u32 = 0x4;
    let state_win11 = ProcessPowerThrottlingState {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        control_mask: EXECUTION_SPEED | IGNORE_TIMER_RESOLUTION,
        state_mask: 0,
    };
    let state_win10 = ProcessPowerThrottlingState {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        control_mask: EXECUTION_SPEED,
        state_mask: 0,
    };
    unsafe {
        let proc_h = GetCurrentProcess();
        let sz = std::mem::size_of::<ProcessPowerThrottlingState>() as u32;
        let ok = SetProcessInformation(
            proc_h,
            PROCESS_POWER_THROTTLING,
            &state_win11 as *const ProcessPowerThrottlingState,
            sz,
        );
        if ok == 0 {
            let _ = SetProcessInformation(
                proc_h,
                PROCESS_POWER_THROTTLING,
                &state_win10 as *const ProcessPowerThrottlingState,
                sz,
            );
        }
    }
}

#[cfg(not(windows))]
pub fn opt_out_of_throttling() {}

#[cfg(windows)]
pub struct HighResWaitableTimer(isize);

#[cfg(windows)]
impl HighResWaitableTimer {
    pub fn new() -> Option<Self> {
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateWaitableTimerExW(
                lp_timer_attributes: *const core::ffi::c_void,
                lp_timer_name: *const u16,
                dw_flags: u32,
                dw_desired_access: u32,
            ) -> isize;
        }
        const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x0000_0002;
        const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
        let h = unsafe {
            CreateWaitableTimerExW(
                core::ptr::null(),
                core::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        if h != 0 && h != -1 {
            Some(Self(h))
        } else {
            None
        }
    }

    pub fn sleep_us(&self, us: u64) {
        if us == 0 {
            return;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn SetWaitableTimer(
                htimer: isize,
                lp_due_time: *const i64,
                l_period: i32,
                pfn_completion_routine: *const core::ffi::c_void,
                lp_arg_to_completion_routine: *const core::ffi::c_void,
                f_resume: i32,
            ) -> i32;
            fn WaitForSingleObject(hhandle: isize, dw_milliseconds: u32) -> u32;
        }
        let mut remaining_us = us.max(100);
        while remaining_us > 0 {
            let chunk_us = remaining_us.min(45_000);
            let due_100ns = -((chunk_us as i64) * 10);
            unsafe {
                if SetWaitableTimer(
                    self.0,
                    &due_100ns,
                    0,
                    core::ptr::null(),
                    core::ptr::null(),
                    0,
                ) != 0
                {
                    let _ = WaitForSingleObject(self.0, 60);
                }
            }
            remaining_us = remaining_us.saturating_sub(chunk_us);
        }
    }
}

#[cfg(windows)]
impl Drop for HighResWaitableTimer {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn CloseHandle(hobject: isize) -> i32;
        }
        if self.0 != 0 && self.0 != -1 {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
pub fn set_video_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_NORMAL,
    };
    #[link(name = "avrt")]
    extern "system" {
        fn AvSetMmThreadCharacteristicsW(
            task_name: *const u16,
            task_index: *mut u32,
        ) -> isize;
        fn AvSetMmThreadPriority(avrt_handle: isize, priority: i32) -> i32;
    }
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
        let task: [u16; 8] = [
            b'C' as u16,
            b'a' as u16,
            b'p' as u16,
            b't' as u16,
            b'u' as u16,
            b'r' as u16,
            b'e' as u16,
            0,
        ];
        let mut idx: u32 = 0;
        let h = AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut idx);
        if h != 0 {
            let _ = AvSetMmThreadPriority(h, 0);
            THREAD_AVRT_GUARD.with(|cell| {
                *cell.borrow_mut() = Some(AvrtThreadGuard(h));
            });
        }
    }
}

#[cfg(not(windows))]
pub fn set_video_priority() {}

#[cfg(windows)]
pub fn set_audio_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    #[link(name = "avrt")]
    extern "system" {
        fn AvSetMmThreadCharacteristicsW(
            task_name: *const u16,
            task_index: *mut u32,
        ) -> isize;
        fn AvSetMmThreadPriority(avrt_handle: isize, priority: i32) -> i32;
    }
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        let task: [u16; 10] = [
            b'P' as u16,
            b'r' as u16,
            b'o' as u16,
            b' ' as u16,
            b'A' as u16,
            b'u' as u16,
            b'd' as u16,
            b'i' as u16,
            b'o' as u16,
            0,
        ];
        let mut idx: u32 = 0;
        let h = AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut idx);
        if h != 0 {
            let _ = AvSetMmThreadPriority(h, 0);
            THREAD_AVRT_GUARD.with(|cell| {
                *cell.borrow_mut() = Some(AvrtThreadGuard(h));
            });
        }
    }
}

#[cfg(not(windows))]
pub fn set_audio_priority() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_background_priority_toggle_on_worker_thread() {
        let h = std::thread::Builder::new()
            .name("clotch-test-prio".into())
            .spawn(|| {
                let bg_enabled = set_background_priority();
                if bg_enabled {
                    end_background_priority();
                }
                bg_enabled
            })
            .expect("worker thread spawn");
        let res = h.join().expect("worker thread should not panic");
        #[cfg(windows)]
        assert!(res);
        #[cfg(not(windows))]
        assert!(!res);
    }
}
