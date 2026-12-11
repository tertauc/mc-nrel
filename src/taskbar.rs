//! 在系统任务栏显示下载进度。Windows 使用 ITaskbarList3，其他平台为空实现。

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{HWND, S_OK};
    use windows_sys::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::UI::Shell::{TBPF_NORMAL, TBPF_NOPROGRESS, TaskbarList};

    /// ITaskbarList3 虚表前段，只用到进度相关方法。
    #[allow(dead_code)]
    #[derive(Clone, Copy)]
    #[repr(C)]
    struct Vtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const windows_sys::core::GUID, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        hr_init: unsafe extern "system" fn(*mut c_void) -> i32,
        add_tab: unsafe extern "system" fn(*mut c_void, HWND) -> i32,
        delete_tab: unsafe extern "system" fn(*mut c_void, HWND) -> i32,
        activate_tab: unsafe extern "system" fn(*mut c_void, HWND) -> i32,
        set_active_alt: unsafe extern "system" fn(*mut c_void, HWND) -> i32,
        mark_fullscreen_window: unsafe extern "system" fn(*mut c_void, HWND, i32) -> i32,
        set_progress_value: unsafe extern "system" fn(*mut c_void, HWND, u64, u64) -> i32,
        set_progress_state: unsafe extern "system" fn(*mut c_void, HWND, i32) -> i32,
    }

    #[repr(C)]
    struct TaskbarObject {
        vtbl: *const Vtbl,
    }

    const IID_ITASKBARLIST3: windows_sys::core::GUID =
        windows_sys::core::GUID::from_u128(0xea1afb91_9e28_4b86_90e9_9e9f8a5eefaf);

    pub struct Taskbar {
        ptr: *mut TaskbarObject,
        hwnd: HWND,
    }

    impl Taskbar {
        pub fn new() -> Self {
            unsafe {
                let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
                let mut ptr: *mut c_void = std::ptr::null_mut();
                let hr = CoCreateInstance(
                    &TaskbarList,
                    std::ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &IID_ITASKBARLIST3,
                    &mut ptr,
                );
                if hr != S_OK || ptr.is_null() {
                    return Self {
                        ptr: std::ptr::null_mut(),
                        hwnd: std::ptr::null_mut(),
                    };
                }
                let object = ptr.cast::<TaskbarObject>();
                let vtbl = *(*object).vtbl;
                if (vtbl.hr_init)(ptr) != S_OK {
                    (vtbl.release)(ptr);
                    return Self {
                        ptr: std::ptr::null_mut(),
                        hwnd: std::ptr::null_mut(),
                    };
                }
                Self {
                    ptr: object,
                    hwnd: GetConsoleWindow(),
                }
            }
        }

        /// 设置任务栏进度，`ratio` 取值 0.0–1.0。
        pub fn set(&self, ratio: f64) {
            if self.ptr.is_null() || self.hwnd.is_null() {
                return;
            }
            unsafe {
                let vtbl = *(*self.ptr).vtbl;
                let total = 1000u64;
                let done = (ratio.clamp(0.0, 1.0) * total as f64) as u64;
                (vtbl.set_progress_state)(self.ptr.cast(), self.hwnd, TBPF_NORMAL);
                (vtbl.set_progress_value)(self.ptr.cast(), self.hwnd, done, total);
            }
        }

        /// 清除任务栏进度。
        pub fn clear(&self) {
            if self.ptr.is_null() || self.hwnd.is_null() {
                return;
            }
            unsafe {
                let vtbl = *(*self.ptr).vtbl;
                (vtbl.set_progress_state)(self.ptr.cast(), self.hwnd, TBPF_NOPROGRESS);
            }
        }
    }

    impl Drop for Taskbar {
        fn drop(&mut self) {
            self.clear();
            if !self.ptr.is_null() {
                unsafe {
                    let vtbl = *(*self.ptr).vtbl;
                    (vtbl.release)(self.ptr.cast());
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub struct Taskbar;

    impl Taskbar {
        pub fn new() -> Self {
            Self
        }

        pub fn set(&self, _ratio: f64) {}

        pub fn clear(&self) {}
    }
}

pub use imp::Taskbar;
