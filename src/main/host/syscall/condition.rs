use linux_api::signal::Signal;
use shadow_shim_helper_rs::emulated_time::EmulatedTime;
use shadow_shim_helper_rs::util::SendPointer;

use crate::cshadow as c;
use crate::host::descriptor::OpenFile;
use crate::host::host::Host;
use crate::host::process::Process;
use crate::host::syscall::Trigger;
use crate::host::thread::Thread;

/// An owned syscall condition.
#[derive(Debug, PartialEq, Eq)]
pub struct SyscallCondition {
    inner: SendPointer<c::SysCallCondition>,
}

impl SyscallCondition {
    /// Constructor.
    // TODO: Add support for taking a Timer, ideally after we have a Rust
    // implementation or wrapper.
    pub fn new(trigger: Trigger) -> Self {
        Self {
            inner: unsafe { SendPointer::new(c::syscallcondition_new(trigger.into())) },
        }
    }

    /// Create a new syscall condition that triggers a wakeup on the calling thread only after the
    /// `abs_wakeup_time` has been reached.
    ///
    /// Panics if `abs_wakeup_time` is before the current emulated time.
    pub fn new_from_wakeup_time(abs_wakeup_time: EmulatedTime) -> Self {
        let c_emutime = EmulatedTime::to_c_emutime(Some(abs_wakeup_time));
        Self {
            inner: unsafe { SendPointer::new(c::syscallcondition_newWithAbsTimeout(c_emutime)) },
        }
    }

    pub fn active_file(&self) -> Option<&OpenFile> {
        let file_ptr = unsafe { c::syscallcondition_getActiveFile(self.inner.ptr()) };

        if file_ptr.is_null() {
            return None;
        }

        Some(unsafe { file_ptr.as_ref() }.unwrap())
    }

    pub fn set_active_file(&mut self, file: OpenFile) {
        let file_ptr = Box::into_raw(Box::new(file));
        unsafe { c::syscallcondition_setActiveFile(self.inner.ptr(), file_ptr) };
    }

    pub fn wakeup_for_signal(&mut self, host: &Host, signal: Signal) -> bool {
        unsafe { c::syscallcondition_wakeupForSignal(self.inner.ptr(), host, signal.into()) }
    }

    pub fn timeout(&self) -> Option<EmulatedTime> {
        let timeout = unsafe { c::syscallcondition_getTimeout(self.inner.ptr()) };
        EmulatedTime::from_c_emutime(timeout)
    }

    pub fn set_timeout(&mut self, timeout: Option<EmulatedTime>) {
        let timeout = EmulatedTime::to_c_emutime(timeout);
        unsafe { c::syscallcondition_setTimeout(self.inner.ptr(), timeout) };
    }

    pub fn cancel(&self) {
        unsafe { c::syscallcondition_cancel(self.inner.ptr()) }
    }

    pub fn wait(&self, host: &Host, process: &Process, thread: &Thread) {
        unsafe { c::syscallcondition_waitNonblock(self.inner.ptr(), host, process, thread) };
    }
}

impl Drop for SyscallCondition {
    fn drop(&mut self) {
        unsafe { c::syscallcondition_cancel(self.inner.ptr()) };
        unsafe { c::syscallcondition_unref(self.inner.ptr()) };
    }
}
