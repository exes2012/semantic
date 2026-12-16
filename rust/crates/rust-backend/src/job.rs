//! Windows Job Object binding child `rust-analyzer` processes with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so an abrupt exit never leaves orphaned
//! language-server processes holding RAM.

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct WindowsJobObject {
        handle: HANDLE,
    }

    // SAFETY: Win32 job object HANDLE is process-global and thread-safe for
    // AssignProcessToJobObject; CloseHandle runs solely in Drop with exclusive &mut self.
    unsafe impl Send for WindowsJobObject {}
    unsafe impl Sync for WindowsJobObject {}

    impl WindowsJobObject {
        pub fn new() -> Option<Self> {
            // SAFETY: Null security attributes and unnamed job object are valid Win32 inputs.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                let err = std::io::Error::last_os_error();
                eprintln!("[rust-backend] CreateJobObjectW failed: {err}");
                return None;
            }

            // SAFETY: POD Win32 struct zero-initialized with only LimitFlags set.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            // SAFETY: `info` has exact size matching JobObjectExtendedLimitInformation.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };

            if ok == 0 {
                let err = std::io::Error::last_os_error();
                eprintln!("[rust-backend] SetInformationJobObject failed: {err}");
                // SAFETY: Valid handle created above.
                unsafe {
                    CloseHandle(handle);
                }
                return None;
            }

            Some(Self { handle })
        }

        pub fn attach_child(&self, child: &tokio::process::Child) -> bool {
            let Some(raw_handle) = child.raw_handle() else {
                eprintln!(
                    "[rust-backend] WindowsJobObject::attach_child skipped: child has no raw_handle (pid={:?})",
                    child.id()
                );
                return false;
            };
            // SAFETY: `self.handle` is a live job handle and `raw_handle` is a valid process handle.
            let ok = unsafe { AssignProcessToJobObject(self.handle, raw_handle as HANDLE) };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                eprintln!(
                    "[rust-backend] AssignProcessToJobObject failed (pid={:?}): {err}",
                    child.id()
                );
                return false;
            }
            true
        }
    }

    impl Drop for WindowsJobObject {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: Owned job handle closed once on Drop, killing assigned children.
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = ptr::null_mut();
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub struct WindowsJobObject;

    impl WindowsJobObject {
        pub fn new() -> Option<Self> {
            Some(Self)
        }

        pub fn attach_child(&self, _child: &tokio::process::Child) -> bool {
            true
        }
    }
}

pub use imp::WindowsJobObject;
