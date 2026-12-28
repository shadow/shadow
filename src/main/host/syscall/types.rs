//! Types used in emulating syscalls.

use std::marker::PhantomData;
use std::mem::size_of;

use linux_api::errno::Errno;
use log::Level::Debug;
use log::*;
use shadow_shim_helper_rs::emulated_time::EmulatedTime;
use shadow_shim_helper_rs::syscall_types::{ForeignPtr, SyscallReg};

use crate::cshadow as c;
use crate::host::descriptor::{File, FileState, OpenFile};
use crate::host::futex_table::Futex;
use crate::host::syscall::Trigger;
use crate::host::syscall::condition::SyscallCondition;
use crate::host::syscall::handler::SyscallContext;
use crate::host::watcher::{WatchEvent, WatchList};

/// Wrapper around a [`ForeignPtr`] that encapsulates its size and current position.
#[derive(Copy, Clone)]
pub struct ForeignArrayPtr<T> {
    base: ForeignPtr<T>,
    count: usize,
    _phantom: std::marker::PhantomData<T>,
}

impl<T> std::fmt::Debug for ForeignArrayPtr<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForeignArrayPtr")
            .field("base", &self.base)
            .field("count", &self.count)
            .field("size_of::<T>", &size_of::<T>())
            .finish()
    }
}

impl<T> ForeignArrayPtr<T> {
    /// Creates a typed pointer. Note though that the pointer *isn't* guaranteed
    /// to be aligned for `T`.
    pub fn new(ptr: ForeignPtr<T>, count: usize) -> Self {
        if log_enabled!(Debug) && usize::from(ptr) % std::mem::align_of::<T>() != 0 {
            // Linux allows unaligned pointers from user-space, being careful to
            // avoid unaligned accesses that aren's supported by the CPU.
            // https://www.kernel.org/doc/html/latest/core-api/unaligned-memory-access.html.
            //
            // We do the same (e.g. by avoiding direct dereference of such
            // pointers even if mmap'd into shadow), but some bugs may slip
            // through (e.g. by asking for a u8 pointer from the mapping code,
            // but then casting it to some other type). Here we leave a debug
            // message here as a sign-post that this could be the root cause of
            // weirdness that happens afterwards.
            debug!(
                "Creating unaligned pointer {ptr:?}. This is legal, but could trigger latent bugs."
            );
        }
        ForeignArrayPtr {
            base: ptr,
            count,
            _phantom: PhantomData,
        }
    }

    /// Raw foreign pointer.
    pub fn ptr(&self) -> ForeignPtr<T> {
        self.base
    }

    /// Number of items pointed to.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn is_null(&self) -> bool {
        self.base.is_null()
    }

    /// Cast to type `U`. Fails if the total size isn't a multiple of `sizeof<U>`.
    pub fn cast<U>(&self) -> Option<ForeignArrayPtr<U>> {
        let count_bytes = self.count * size_of::<T>();
        if !count_bytes.is_multiple_of(size_of::<U>()) {
            return None;
        }
        Some(ForeignArrayPtr::new(
            self.base.cast::<U>(),
            count_bytes / size_of::<U>(),
        ))
    }

    /// Cast to u8. Infallible since `size_of<u8>` is 1.
    pub fn cast_u8(&self) -> ForeignArrayPtr<u8> {
        self.cast::<u8>().unwrap()
    }

    /// Return a slice of this pointer.
    pub fn slice<R: std::ops::RangeBounds<usize>>(&self, range: R) -> ForeignArrayPtr<T> {
        use std::ops::Bound;
        let excluded_end = match range.end_bound() {
            Bound::Included(e) => e + 1,
            Bound::Excluded(e) => *e,
            Bound::Unbounded => self.count,
        };
        let included_start = match range.start_bound() {
            Bound::Included(s) => *s,
            Bound::Excluded(s) => s + 1,
            Bound::Unbounded => 0,
        };
        assert!(included_start <= excluded_end);
        assert!(excluded_end <= self.count);
        // `<=` rather than `<`, to allow empty slice at end of ptr.
        // e.g. `assert_eq!(&[1,2,3][3..3], &[])` passes.
        assert!(included_start <= self.count);

        ForeignArrayPtr {
            base: self.base.add(included_start),
            count: excluded_end - included_start,
            _phantom: PhantomData,
        }
    }
}

// Calling all of these errors is stretching the semantics of 'error' a bit,
// but it makes for fluent programming in syscall handlers using the `?` operator.
#[derive(Debug)]
pub enum SyscallError {
    /// The syscall handler indicated that the invoked syscall failed.
    Failed {
        /// The type of error as specified by the syscall handler.
        errno: linux_api::errno::Errno,
        /// Specifies if the syscall is restartable in case signal causes an
        /// interrupt error.
        restartable: bool,
    },
    /// Completion of the syscall is pending some event, e.g., i/o on a socket.
    Blocked {
        /// Holds the events that need to occur to complete the syscall.
        wakeup: SyscallWakeupMechanism,
        /// Specifies if the syscall is restartable in case signal causes an
        /// interrupt error.
        restartable: bool,
    },
    /// The syscall should be run natively in the managed thread.
    Native,
}

/// A function that can be returned by a syscall handler when it must block on a
/// pending event. This allows a syscall handler to complete in steps, rather
/// that re-executing all syscall logic on resumption.
pub struct ResumeFn(Box<dyn FnOnce(&mut SyscallContext) -> SyscallResult + Send>);

impl ResumeFn {
    /// Create a new resume function to be called when a syscall resumes.
    pub fn new<F>(f: F) -> Self
    where
        F: FnOnce(&mut SyscallContext) -> SyscallResult + Send + 'static,
    {
        Self(Box::new(f))
    }

    /// Call the configured resume function.
    pub fn call(self, ctx: &mut SyscallContext) -> SyscallResult {
        (self.0)(ctx)
    }
}

impl std::fmt::Debug for ResumeFn {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("ResumeFn(..)")
    }
}

/// Temporary enum while we migrate to a Rust wakeup mechanism.
#[derive(Debug)]
pub enum SyscallWakeupMechanism {
    Legacy(SyscallCondition),
    Modern {
        events: WatchList,
        resume_fn: Option<ResumeFn>,
        open_file: Option<OpenFile>,
    },
}

pub type SyscallResult = Result<SyscallReg, SyscallError>;

impl From<SyscallReturn> for SyscallResult {
    fn from(r: SyscallReturn) -> Self {
        match r {
            SyscallReturn::Done(x) => {
                match crate::utility::syscall::raw_return_value_to_result(i64::from(x.retval)) {
                    Ok(r) => Ok(r),
                    Err(e) => Err(SyscallError::Failed {
                        errno: e,
                        restartable: x.restartable,
                    }),
                }
            }
            // SAFETY: XXX: We're assuming x.file points to a valid c::LegacyFile.
            SyscallReturn::BlockFile(x) => Err(SyscallError::Blocked {
                wakeup: SyscallWakeupMechanism::Legacy(SyscallCondition::new(
                    Trigger::from_legacy_file(x.file, x.state),
                )),
                restartable: x.restartable,
            }),
            // SAFETY: XXX: We're assuming x.file points to a valid c::LegacyFile.
            SyscallReturn::BlockFileTimeout(x) => {
                let mut condition =
                    SyscallCondition::new(Trigger::from_legacy_file(x.file, x.state));
                let timeout = EmulatedTime::from_c_emutime(x.timeout).unwrap();
                condition.set_timeout(Some(timeout));

                Err(SyscallError::Blocked {
                    wakeup: SyscallWakeupMechanism::Legacy(condition),
                    restartable: x.restartable,
                })
            }
            SyscallReturn::Native => Err(SyscallError::Native),
        }
    }
}

impl From<linux_api::errno::Errno> for SyscallError {
    fn from(e: linux_api::errno::Errno) -> Self {
        SyscallError::Failed {
            errno: e,
            restartable: false,
        }
    }
}

impl From<std::io::Error> for SyscallError {
    fn from(e: std::io::Error) -> Self {
        match std::io::Error::raw_os_error(&e) {
            Some(e) => SyscallError::Failed {
                // this probably won't panic if rust's io::Error does only return "raw os" error
                // values
                errno: Errno::try_from(u16::try_from(e).unwrap()).unwrap(),
                restartable: false,
            },
            None => {
                let default = Errno::ENOTSUP;
                warn!("Mapping error {e} to {default}");
                SyscallError::from(default)
            }
        }
    }
}

impl SyscallError {
    pub fn new_blocked_on(events: WatchList, resume_fn: ResumeFn, restartable: bool) -> Self {
        Self::Blocked {
            wakeup: SyscallWakeupMechanism::Modern {
                events,
                resume_fn: Some(resume_fn),
                open_file: None,
            },
            restartable,
        }
    }

    pub fn new_blocked_on_file(file: File, state: FileState, restartable: bool) -> Self {
        Self::Blocked {
            wakeup: SyscallWakeupMechanism::Modern {
                events: WatchList::new().with_signal().with_file(file, state),
                resume_fn: None,
                open_file: None,
            },
            restartable,
        }
    }

    pub fn new_blocked_on_child(restartable: bool) -> Self {
        Self::Blocked {
            wakeup: SyscallWakeupMechanism::Legacy(SyscallCondition::new(Trigger::child())),
            restartable,
        }
    }

    pub fn new_blocked_on_futex(
        futex: Futex,
        until: Option<EmulatedTime>,
        restartable: bool,
    ) -> Self {
        let mut events = WatchList::new().with_signal().with_futex(futex);
        if let Some(t) = until {
            events = events.with_timeout(t);
        }

        Self::Blocked {
            wakeup: SyscallWakeupMechanism::Modern {
                events,
                resume_fn: None,
                open_file: None,
            },
            restartable,
        }
    }

    pub fn new_blocked_until(unblock_time: EmulatedTime, restartable: bool) -> Self {
        Self::Blocked {
            wakeup: SyscallWakeupMechanism::Modern {
                events: WatchList::new().with_signal().with_timeout(unblock_time),
                resume_fn: None,
                open_file: None,
            },
            restartable,
        }
    }

    pub fn new_interrupted(restartable: bool) -> Self {
        Self::Failed {
            errno: Errno::EINTR,
            restartable,
        }
    }

    /// Adds a timeout as a reason a pending syscall could become unblocked.
    /// This call has no effect on Failed or Native error types.
    pub fn with_timeout(mut self, unblock_time: EmulatedTime) -> Self {
        if let Self::Blocked { wakeup, .. } = &mut self {
            match wakeup {
                SyscallWakeupMechanism::Legacy(cond) => cond.set_timeout(Some(unblock_time)),
                SyscallWakeupMechanism::Modern { events, .. } => {
                    events.push(WatchEvent::Timeout(unblock_time));
                }
            }
        }
        self
    }

    /// Holds the file open while the error is in a Blocked state. This call
    /// has no effect on Failed or Native error types.
    pub fn with_ofile(mut self, ofile: OpenFile) -> Self {
        if let Self::Blocked { wakeup, .. } = &mut self {
            match wakeup {
                SyscallWakeupMechanism::Legacy(cond) => cond.set_active_file(ofile),
                SyscallWakeupMechanism::Modern { open_file, .. } => *open_file = Some(ofile),
            }
        }
        self
    }

    pub fn has_errno(&self, e: Errno) -> bool {
        matches!(self, Self::Failed { errno, .. } if *errno == e)
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct SyscallReturnDone {
    pub retval: SyscallReg,
    // Only meaningful when `retval` is -EINTR.
    //
    // Whether the interrupted syscall is restartable.
    pub restartable: bool,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct SyscallReturnBlockedOnLegacyFile {
    pub file: *mut c::LegacyFile,
    pub state: FileState,
    // True if the syscall is restartable in the case that it was interrupted by
    // a signal. e.g. if the syscall was a `read` operation on a socket without
    // a configured timeout. See socket(7).
    pub restartable: bool,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct SyscallReturnBlockedOnLegacyFileWithTimeout {
    pub file: *mut c::LegacyFile,
    pub state: FileState,
    // True if the syscall is restartable in the case that it was interrupted by
    // a signal. e.g. if the syscall was a `read` operation on a socket without
    // a configured timeout. See socket(7).
    pub restartable: bool,
    pub timeout: c::CEmulatedTime,
}

#[derive(Copy, Clone, Debug)]
#[repr(i8, C)]
pub enum SyscallReturn {
    /// Done executing the syscall; ready to let the plugin thread resume.
    Done(SyscallReturnDone),
    /// We don't have the result yet.
    BlockFile(SyscallReturnBlockedOnLegacyFile),
    BlockFileTimeout(SyscallReturnBlockedOnLegacyFileWithTimeout),
    /// Direct plugin to make the syscall natively.
    Native,
}

mod export {
    use shadow_shim_helper_rs::syscall_types::UntypedForeignPtr;

    use super::*;

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_makeDone(retval: SyscallReg) -> SyscallReturn {
        SyscallReturn::Done(SyscallReturnDone {
            retval,
            restartable: false,
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_makeDoneI64(retval: i64) -> SyscallReturn {
        SyscallReturn::Done(SyscallReturnDone {
            retval: retval.into(),
            restartable: false,
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_makeDoneU64(retval: u64) -> SyscallReturn {
        SyscallReturn::Done(SyscallReturnDone {
            retval: retval.into(),
            restartable: false,
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_makeDonePtr(
        retval: UntypedForeignPtr,
    ) -> SyscallReturn {
        SyscallReturn::Done(SyscallReturnDone {
            retval: retval.into(),
            restartable: false,
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_makeDoneErrno(err: i32) -> SyscallReturn {
        debug_assert!(err > 0);
        // Should use `syscallreturn_makeInterrupted` instead
        debug_assert!(err != libc::EINTR);
        SyscallReturn::Done(SyscallReturnDone {
            retval: (-err).into(),
            restartable: false,
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_makeInterrupted(
        restartable: bool,
    ) -> SyscallReturn {
        SyscallReturn::Done(SyscallReturnDone {
            retval: (-libc::EINTR).into(),
            restartable,
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_makeBlockedOnLegacyFile(
        file: *mut c::LegacyFile,
        state: FileState,
        restartable: bool,
    ) -> SyscallReturn {
        SyscallReturn::BlockFile(SyscallReturnBlockedOnLegacyFile {
            file,
            state,
            restartable,
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_makeBlockedOnLegacyFileWithTimeout(
        file: *mut c::LegacyFile,
        state: FileState,
        restartable: bool,
        timeout: c::CEmulatedTime,
    ) -> SyscallReturn {
        SyscallReturn::BlockFileTimeout(SyscallReturnBlockedOnLegacyFileWithTimeout {
            file,
            state,
            restartable,
            timeout,
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_makeNative() -> SyscallReturn {
        SyscallReturn::Native
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C-unwind" fn syscallreturn_done(
        scr: *mut SyscallReturn,
    ) -> *mut SyscallReturnDone {
        let scr = unsafe { scr.as_mut().unwrap() };
        let SyscallReturn::Done(d) = scr else {
            panic!("Unexpected scr {scr:?}");
        };
        d
    }
}
