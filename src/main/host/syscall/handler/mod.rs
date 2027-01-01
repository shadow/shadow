use std::borrow::Cow;

#[cfg(feature = "perf_timers")]
use std::time::Duration;

use linux_api::errno::Errno;
use linux_api::signal::Signal;
use linux_api::syscall::SyscallNum;
use shadow_shim_helper_rs::HostId;
use shadow_shim_helper_rs::emulated_time::EmulatedTime;
use shadow_shim_helper_rs::shadow_syscalls::ShadowSyscallNum;
use shadow_shim_helper_rs::simulation_time::SimulationTime;
use shadow_shim_helper_rs::syscall_types::SyscallArgs;
use shadow_shim_helper_rs::syscall_types::SyscallReg;
use shadow_shim_helper_rs::util::SendPointer;

use crate::core::worker::Worker;
use crate::cshadow as c;
use crate::host::context::ThreadContext;
use crate::host::descriptor::Descriptor;
use crate::host::descriptor::OpenFile;
use crate::host::descriptor::descriptor_table::{DescriptorHandle, DescriptorTable};
use crate::host::host::Host;
use crate::host::process::ProcessId;
use crate::host::syscall::condition::SyscallCondition;
use crate::host::syscall::formatter::log_syscall_simple;
use crate::host::syscall::is_shadow_syscall;
use crate::host::syscall::types::{
    ResumeFn, SyscallError, SyscallResult, SyscallReturn, SyscallWakeupMechanism,
};
use crate::host::thread::ThreadId;
use crate::host::watcher::{ThreadWakeupWatcher, WatchEvent, WatchList};
use crate::utility::counter::Counter;

#[cfg(feature = "perf_timers")]
use crate::utility::perf_timer::PerfTimer;

mod clone;
mod close_range;
mod epoll;
mod eventfd;
mod fcntl;
mod file;
mod fileat;
mod futex;
mod ioctl;
mod mman;
mod poll;
mod prctl;
mod random;
mod resource;
mod sched;
mod select;
mod shadow;
mod signal;
mod socket;
mod stat;
mod sysinfo;
mod time;
mod timerfd;
mod uio;
mod unistd;
mod wait;

type LegacySyscallFn =
    unsafe extern "C-unwind" fn(*mut SyscallHandler, *const SyscallArgs) -> SyscallReturn;

/// Temporary enum while we migrate to a Rust wakeup mechanism.
#[derive(Debug)]
enum WatcherKind {
    Legacy(SyscallCondition),
    Modern(ThreadWakeupWatcher),
}

/// Encodes the status of a syscall after trying to invoke it.
#[derive(Debug, PartialEq, Eq)]
pub enum SyscallStatus {
    /// The syscall invocation has completed.
    ///
    /// The register holds the return value, which is negative in case the
    /// syscall handler determined there was an error or the syscall was
    /// interrupted.
    ///
    /// The bool is true if the syscall is restartable in the case that it was
    /// interrupted by a signal, e.g., if the syscall was a `read` operation on
    /// a socket without a configured timeout.
    Complete(SyscallReg, bool),
    /// The syscall could not complete yet. It has arranged to be woken up (via
    /// `host_resume`) when an event that allows it to complete has occured.
    Pending,
    /// The syscall should be executed natively in the managed process.
    DoNative,
}

/// Represents the current state of the syscall handler and the most recent
/// attempted syscall invocation.
enum State {
    /// We either have yet to execute a syscall, or the last one completed.
    Idle,
    /// We are currently running a syscall handler.
    ///
    /// Holds a bool that is true if it is running because a pending condition
    /// timeout expired. This is a workaround to support the C API function
    /// `rustsyscallhandler_didListenTimeoutExpire`.
    ///
    /// The bool value is deprecated: it can be removed after the C API function
    /// `rustsyscallhandler_didListenTimeoutExpire` is removed.
    Running(bool),
    /// The previous syscall invocation could not complete because it is, e.g.,
    /// waiting for a socket to be readable/writable or waiting for a timeout.
    /// We store the pending syscall number and other state needed to resume.
    Pending(PendingState),
    /// The previous syscall invocation completed, but we needed to defer the
    /// result to move time forward to absorb unblocked syscall CPU latency. We
    /// can return the completed status when the caller resumes.
    Deferred(SyscallNum, ThreadWakeupWatcher, SyscallStatus),
}

/// Persistent storage for a syscall that is blocked on pending events.
#[derive(Debug)]
struct PendingState {
    num: SyscallNum,
    watcher: WatcherKind,
    resume_fn: Option<ResumeFn>,
    open_file: Option<OpenFile>,
}

// Will eventually contain syscall handler state once migrated from the c handler
pub struct SyscallHandler {
    /// The host that this `SyscallHandler` belongs to. Intended to be used for logging.
    host_id: HostId,
    /// The process that this `SyscallHandler` belongs to. Intended to be used for logging.
    process_id: ProcessId,
    /// The thread that this `SyscallHandler` belongs to. Intended to be used for logging.
    thread_id: ThreadId,
    /// The total number of syscalls that we have handled.
    num_syscalls: u64,
    /// A counter for individual syscalls.
    syscall_counter: Option<Counter>,
    /// The current state of the handler.
    state: State,
    /// We use this epoll to service syscalls that need to block on the status of multiple
    /// descriptors, like poll.
    epoll: SendPointer<c::Epoll>,
    /// The cumulative time consumed while handling the current syscall. This includes the time from
    /// previous calls that ended up blocking.
    #[cfg(feature = "perf_timers")]
    perf_duration_current: Duration,
    /// The total time elapsed while handling all syscalls.
    #[cfg(feature = "perf_timers")]
    perf_duration_total: Duration,
}

impl SyscallHandler {
    pub fn new(
        host_id: HostId,
        process_id: ProcessId,
        thread_id: ThreadId,
        count_syscalls: bool,
    ) -> SyscallHandler {
        SyscallHandler {
            host_id,
            process_id,
            thread_id,
            num_syscalls: 0,
            syscall_counter: count_syscalls.then(Counter::new),
            state: State::Idle,
            epoll: unsafe { SendPointer::new(c::epoll_new()) },
            #[cfg(feature = "perf_timers")]
            perf_duration_current: Duration::ZERO,
            #[cfg(feature = "perf_timers")]
            perf_duration_total: Duration::ZERO,
        }
    }

    pub fn syscall(&mut self, ctx: &ThreadContext, args: &SyscallArgs) -> SyscallStatus {
        // it wouldn't make sense if we were given a different host, process, and thread
        assert_eq!(ctx.host.id(), self.host_id);
        assert_eq!(ctx.process.id(), self.process_id);
        assert_eq!(ctx.thread.id(), self.thread_id);

        let syscall_num = SyscallNum::new(args.number.try_into().unwrap());
        let syscall_name = syscall_num.to_str().unwrap_or("unknown-syscall");

        // We should never invoke a syscall while we are _already_ running one.
        assert!(!matches!(self.state, State::Running(_)));

        let prev_state = std::mem::replace(&mut self.state, State::Idle);

        // Will be Some if we were previously blocked on this syscall.
        let pending_state = match prev_state {
            State::Idle | State::Running(_) => None,
            State::Pending(state) => {
                // Make sure the pending syscall is being executed again.
                let num = state.num;
                assert_eq!(num, syscall_num, "expected syscall {num} got {syscall_num}");
                Some(state)
            }
            State::Deferred(num, watcher, status) => {
                // The syscall was already completed, but we delayed the
                // response to yield the CPU.
                assert_eq!(num, syscall_num, "expected syscall {num} got {syscall_num}");
                assert_ne!(status, SyscallStatus::Pending);

                // Ensure we absorbed all of the CPU time.
                if let Some(WatchEvent::Timeout(t)) = watcher.waking_event().as_ref() {
                    assert!(*t <= Worker::current_time().unwrap());
                } else {
                    panic!("Unknown wakeup while in a deferred state");
                }

                // All time is absorbed, return the deferred result now.
                return status;
            }
        };

        let was_blocked = pending_state.is_some();

        log::trace!(
            "SYSCALL_HANDLER_PRE: {} ({}){} — ({}, tid={})",
            syscall_name,
            args.number,
            if was_blocked {
                " (previously BLOCKed)"
            } else {
                ""
            },
            &*ctx.process.name(),
            ctx.thread.id(),
        );

        // Count the frequency of each syscall, but only on the initial call. This avoids double
        // counting in the case where the initial call blocked at first, but then later became
        // unblocked and is now being handled again here.
        if let Some(syscall_counter) = self.syscall_counter.as_mut()
            && !was_blocked
        {
            syscall_counter.add_one(syscall_name);
        }

        #[cfg(feature = "perf_timers")]
        let timer = PerfTimer::new_started();

        // The previous pending condition is dropped after this block.
        let mut rv = {
            // The context that will be accessible to the syscall handler.
            let mut ctx = SyscallContext {
                objs: ctx,
                args,
                handler: self,
                state: pending_state,
            };

            // We only need to store the did_timeout_expire bool to support C
            // API, which does not have access to the ctx.
            ctx.handler.state = State::Running(ctx.did_timeout_expire());

            Self::run_handler(&mut ctx)
        };

        #[cfg(feature = "perf_timers")]
        {
            // add the cumulative elapsed seconds
            self.perf_duration_current += timer.elapsed();

            log::debug!(
                "Handling syscall {} ({}) took cumulative {} ms",
                syscall_name,
                args.number,
                self.perf_duration_current.as_millis(),
            );
        }

        if !matches!(rv, Err(SyscallError::Blocked { .. })) {
            // the syscall completed, count it and the cumulative time to complete it
            self.num_syscalls += 1;

            #[cfg(feature = "perf_timers")]
            {
                self.perf_duration_total += self.perf_duration_current;
                self.perf_duration_current = Duration::ZERO;
            }
        }

        if log::log_enabled!(log::Level::Trace) {
            let rv_formatted = match &rv {
                Ok(reg) => format!("{}", i64::from(*reg)),
                Err(SyscallError::Failed { errno, .. }) => {
                    format!("{} ({errno})", errno.to_negated_i64())
                }
                Err(SyscallError::Native) => "<native>".to_string(),
                Err(SyscallError::Blocked { .. }) => "<blocked>".to_string(),
            };

            log::trace!(
                "SYSCALL_HANDLER_POST: {} ({}) result {}{} — ({}, tid={})",
                syscall_name,
                args.number,
                if was_blocked { "BLOCK -> " } else { "" },
                rv_formatted,
                &*ctx.process.name(),
                ctx.thread.id(),
            );
        }

        // If the syscall would be blocked, but there's a signal pending, fail with
        // EINTR instead. The shim-side code will run the signal handlers and then
        // either return the EINTR or restart the syscall (See SA_RESTART in
        // signal(7)).
        //
        // We do this check *after* (not before) trying the syscall so that we don't
        // "interrupt" a syscall that wouldn't have blocked in the first place, or
        // that can return a "partial" result when interrupted. e.g. consider the
        // sequence:
        //
        // * Thread is blocked on reading a file descriptor.
        // * The read becomes ready and the thread is scheduled to run.
        // * The thread receives an unblocked signal.
        // * The thread runs again.
        //
        // In this scenario, the `read` call should be allowed to complete successfully.
        // from signal(7):  "If an I/O call on a slow device has already transferred
        // some data by the time it is interrupted by a signal handler, then the
        // call will return a success  status  (normally,  the  number of bytes
        // transferred)."

        if let Err(SyscallError::Blocked { restartable, .. }) = &rv {
            // The syscall wants to block, but is there a signal pending?
            let is_unblocked_signal_pending = ctx
                .thread
                .unblocked_signal_pending(ctx.process, &ctx.host.shim_shmem_lock_borrow().unwrap());

            if is_unblocked_signal_pending {
                // return EINTR instead
                rv = Err(SyscallError::new_interrupted(*restartable));
            }
        }

        let status = match rv {
            // Restartable is N/A for non-error result (and non-EINTR result in particular).
            Ok(reg) => SyscallStatus::Complete(reg, false),
            Err(SyscallError::Failed { errno, restartable }) => {
                let reg = SyscallReg::from(-(i64::from(errno)));
                SyscallStatus::Complete(reg, restartable)
            }
            Err(SyscallError::Blocked { wakeup, .. }) => {
                // We do not need to defer the result in this case.
                let pending_state = match wakeup {
                    SyscallWakeupMechanism::Legacy(cond) => {
                        cond.wait(ctx.host, ctx.process, ctx.thread);
                        PendingState {
                            num: syscall_num,
                            watcher: WatcherKind::Legacy(cond),
                            resume_fn: None,
                            open_file: None,
                        }
                    }
                    SyscallWakeupMechanism::Modern {
                        events,
                        resume_fn,
                        open_file,
                    } => {
                        let (pid, tid) = (ctx.process.id(), ctx.thread.id());
                        let watcher = ThreadWakeupWatcher::new(ctx.host, pid, tid, events);
                        PendingState {
                            num: syscall_num,
                            watcher: WatcherKind::Modern(watcher),
                            resume_fn,
                            open_file,
                        }
                    }
                };
                self.state = State::Pending(pending_state);
                return SyscallStatus::Pending;
            }
            Err(SyscallError::Native) => SyscallStatus::DoNative,
        };

        if ctx.process.is_running()
            && let Some(defer_time) = self.handle_unblocked_latency(ctx, syscall_num)
        {
            // We have determined we need to wait to return this result to yield
            // the CPU. Set up a wakeup mechanism specifically for this wait.
            // Note: we do not wait for the signal event here, so we are
            // simulating an uninterruptable CPU blockage.
            let events = WatchList::new().with_timeout(defer_time);
            let (pid, tid) = (ctx.process.id(), ctx.thread.id());
            let watcher = ThreadWakeupWatcher::new(ctx.host, pid, tid, events);
            self.state = State::Deferred(syscall_num, watcher, status);
            SyscallStatus::Pending
        } else {
            self.state = State::Idle;
            status
        }
    }

    /// Increments unblocked syscall latency, and attempts to absorb any latency
    /// now if possible by adjusting the worker time. If we were unable to
    /// absorb all time in this manner, we return the amount of remaining time
    /// that we still need to absorb (which we can do by deferring our return of
    /// the syscall result.)
    fn handle_unblocked_latency(
        &mut self,
        ctx: &ThreadContext,
        num: SyscallNum,
    ) -> Option<EmulatedTime> {
        let host_shmem = ctx.host.shim_shmem();
        let mut host_shmem_prot = ctx.host.shim_shmem_lock_borrow_mut().unwrap();

        // Increment unblocked syscall latency, but only for
        // non-shadow-syscalls, since the latter are part of Shadow's internal
        // plumbing; they shouldn't necessarily "consume" time.
        if ctx.host.shim_shmem().model_unblocked_syscall_latency && !is_shadow_syscall(num) {
            host_shmem_prot.unapplied_cpu_latency += host_shmem.unblocked_syscall_latency;
        }

        log::trace!(
            "Unapplied CPU latency amt={}ns max={}ns",
            host_shmem_prot.unapplied_cpu_latency.as_nanos(),
            host_shmem.max_unapplied_cpu_latency.as_nanos()
        );

        if host_shmem_prot.unapplied_cpu_latency > host_shmem.max_unapplied_cpu_latency {
            let new_time = Worker::current_time().unwrap()
                + core::mem::replace(
                    &mut host_shmem_prot.unapplied_cpu_latency,
                    SimulationTime::ZERO,
                );
            if new_time <= Worker::max_event_runahead_time(ctx.host) {
                // The new time is early enough that we can safely just
                // increment to that time. i.e. there are no threads or other
                // events scheduled to run on this worker before `new_time`.
                log::trace!(
                    "Reached max-unapplied-cpu-latency, but not max runahead; Incrementing time"
                );
                Worker::set_current_time(new_time);
            } else {
                // We can't safely increment to the new time, e.g. because there
                // are other events or the end of the current scheduler round
                // scheduled to happen first.  Reschedule the current thread to
                // run at the new time instead of incrementing it.
                log::trace!("Reached max-unapplied-cpu-latency, and max runahead; Rescheduling");

                // Defer the result until the new time.
                return Some(new_time);
            }
        }

        None
    }

    /// If there is a pending or deferred syscall, and it is not yet scheduled
    /// to wake up, then we schedule a wakeup (which will happen via a call to
    /// `host_resume()`). We return true if we delivered the interrupt sigal, or
    /// false if we are not in an interruptable state.
    pub fn interrupt_with_signal(&mut self, host: &Host, signal: Signal) -> bool {
        match &mut self.state {
            State::Idle | State::Running(_) => false,
            State::Pending(state) => {
                match &mut state.watcher {
                    WatcherKind::Legacy(cond) => {
                        cond.wakeup_for_signal(host, signal);
                    }
                    WatcherKind::Modern(watcher) => watcher.interrupt(host, signal),
                };
                true
            }
            State::Deferred(_, watcher, _) => {
                watcher.interrupt(host, signal);
                true
            }
        }
    }

    /// Cancels any pending wakeups we may have scheduled.
    pub fn handle_process_exit(&mut self) {
        // Drop any syscall condition we are holding to cancel a pending wakeup.
        self.state = State::Idle;
    }

    #[allow(non_upper_case_globals)]
    fn run_handler(mut ctx: &mut SyscallContext) -> SyscallResult {
        let syscall_num = SyscallNum::new(ctx.args.number.try_into().unwrap());
        let syscall_name = syscall_num.to_str().unwrap_or("unknown-syscall");

        macro_rules! handle {
            ($f:ident) => {{
                // Call the resume function if the handler previously blocked
                // and provided one, otherwise call the main handler function.
                let rv =
                    if let Some(resume_fn) = ctx.state.as_mut().and_then(|s| s.resume_fn.take()) {
                        resume_fn.call(&mut ctx)
                    } else {
                        SyscallHandlerFn::call(Self::$f, &mut ctx)
                    };

                // log the syscall if enabled
                if let Some(strace_fmt_options) = ctx.objs.process.strace_logging_options() {
                    ctx.objs.process.with_strace_file(|file| {
                        crate::utility::macros::SyscallLogger::$f(
                            file,
                            ctx.args.args,
                            &rv,
                            strace_fmt_options,
                            ctx.objs.thread.id(),
                            &*ctx.objs.process.memory_borrow(),
                        )
                        .unwrap();
                    });
                }

                rv
            }};
        }

        match syscall_num {
            // SHADOW-HANDLED SYSCALLS
            //
            SyscallNum::NR_accept => handle!(accept),
            SyscallNum::NR_accept4 => handle!(accept4),
            SyscallNum::NR_arch_prctl => handle!(arch_prctl),
            SyscallNum::NR_alarm => handle!(alarm),
            SyscallNum::NR_bind => handle!(bind),
            SyscallNum::NR_brk => handle!(brk),
            SyscallNum::NR_capget => handle!(capget),
            SyscallNum::NR_capset => handle!(capset),
            SyscallNum::NR_chdir => handle!(chdir),
            SyscallNum::NR_clock_getres => handle!(clock_getres),
            SyscallNum::NR_clock_nanosleep => handle!(clock_nanosleep),
            SyscallNum::NR_clone => handle!(clone),
            SyscallNum::NR_clone3 => handle!(clone3),
            SyscallNum::NR_close => handle!(close),
            SyscallNum::NR_close_range => handle!(close_range),
            SyscallNum::NR_connect => handle!(connect),
            SyscallNum::NR_creat => handle!(creat),
            SyscallNum::NR_dup => handle!(dup),
            SyscallNum::NR_dup2 => handle!(dup2),
            SyscallNum::NR_dup3 => handle!(dup3),
            SyscallNum::NR_epoll_create => handle!(epoll_create),
            SyscallNum::NR_epoll_create1 => handle!(epoll_create1),
            SyscallNum::NR_epoll_ctl => handle!(epoll_ctl),
            SyscallNum::NR_epoll_pwait => handle!(epoll_pwait),
            SyscallNum::NR_epoll_pwait2 => handle!(epoll_pwait2),
            SyscallNum::NR_epoll_wait => handle!(epoll_wait),
            SyscallNum::NR_eventfd => handle!(eventfd),
            SyscallNum::NR_eventfd2 => handle!(eventfd2),
            SyscallNum::NR_execve => handle!(execve),
            SyscallNum::NR_execveat => handle!(execveat),
            SyscallNum::NR_exit_group => handle!(exit_group),
            SyscallNum::NR_faccessat => handle!(faccessat),
            SyscallNum::NR_faccessat2 => handle!(faccessat2),
            SyscallNum::NR_fadvise64 => handle!(fadvise64),
            SyscallNum::NR_fallocate => handle!(fallocate),
            SyscallNum::NR_fchmod => handle!(fchmod),
            SyscallNum::NR_fchmodat => handle!(fchmodat),
            SyscallNum::NR_fchmodat2 => handle!(fchmodat2),
            SyscallNum::NR_fchown => handle!(fchown),
            SyscallNum::NR_fchownat => handle!(fchownat),
            SyscallNum::NR_fcntl => handle!(fcntl),
            SyscallNum::NR_fdatasync => handle!(fdatasync),
            SyscallNum::NR_fgetxattr => handle!(fgetxattr),
            SyscallNum::NR_flistxattr => handle!(flistxattr),
            SyscallNum::NR_flock => handle!(flock),
            SyscallNum::NR_fork => handle!(fork),
            SyscallNum::NR_fremovexattr => handle!(fremovexattr),
            SyscallNum::NR_fsetxattr => handle!(fsetxattr),
            SyscallNum::NR_fstat => handle!(fstat),
            SyscallNum::NR_fstatfs => handle!(fstatfs),
            SyscallNum::NR_fsync => handle!(fsync),
            SyscallNum::NR_ftruncate => handle!(ftruncate),
            SyscallNum::NR_futex => handle!(futex),
            SyscallNum::NR_futimesat => handle!(futimesat),
            SyscallNum::NR_get_robust_list => handle!(get_robust_list),
            SyscallNum::NR_getdents => handle!(getdents),
            SyscallNum::NR_getdents64 => handle!(getdents64),
            SyscallNum::NR_getitimer => handle!(getitimer),
            SyscallNum::NR_getpeername => handle!(getpeername),
            SyscallNum::NR_getpgid => handle!(getpgid),
            SyscallNum::NR_getpgrp => handle!(getpgrp),
            SyscallNum::NR_getpid => handle!(getpid),
            SyscallNum::NR_getppid => handle!(getppid),
            SyscallNum::NR_getrandom => handle!(getrandom),
            SyscallNum::NR_getrlimit => handle!(getrlimit),
            SyscallNum::NR_getsid => handle!(getsid),
            SyscallNum::NR_getsockname => handle!(getsockname),
            SyscallNum::NR_getsockopt => handle!(getsockopt),
            SyscallNum::NR_gettid => handle!(gettid),
            SyscallNum::NR_ioctl => handle!(ioctl),
            SyscallNum::NR_kill => handle!(kill),
            SyscallNum::NR_linkat => handle!(linkat),
            SyscallNum::NR_listen => handle!(listen),
            SyscallNum::NR_lseek => handle!(lseek),
            SyscallNum::NR_mkdirat => handle!(mkdirat),
            SyscallNum::NR_mknodat => handle!(mknodat),
            SyscallNum::NR_mmap => handle!(mmap),
            SyscallNum::NR_mprotect => handle!(mprotect),
            SyscallNum::NR_mremap => handle!(mremap),
            SyscallNum::NR_munmap => handle!(munmap),
            SyscallNum::NR_nanosleep => handle!(nanosleep),
            SyscallNum::NR_newfstatat => handle!(newfstatat),
            SyscallNum::NR_open => handle!(open),
            SyscallNum::NR_openat => handle!(openat),
            SyscallNum::NR_pipe => handle!(pipe),
            SyscallNum::NR_pipe2 => handle!(pipe2),
            SyscallNum::NR_poll => handle!(poll),
            SyscallNum::NR_ppoll => handle!(ppoll),
            SyscallNum::NR_prctl => handle!(prctl),
            SyscallNum::NR_pread64 => handle!(pread64),
            SyscallNum::NR_preadv => handle!(preadv),
            SyscallNum::NR_preadv2 => handle!(preadv2),
            SyscallNum::NR_prlimit64 => handle!(prlimit64),
            SyscallNum::NR_pselect6 => handle!(pselect6),
            SyscallNum::NR_pwrite64 => handle!(pwrite64),
            SyscallNum::NR_pwritev => handle!(pwritev),
            SyscallNum::NR_pwritev2 => handle!(pwritev2),
            SyscallNum::NR_read => handle!(read),
            SyscallNum::NR_readahead => handle!(readahead),
            SyscallNum::NR_readlink => handle!(readlink),
            SyscallNum::NR_readlinkat => handle!(readlinkat),
            SyscallNum::NR_readv => handle!(readv),
            SyscallNum::NR_recvfrom => handle!(recvfrom),
            SyscallNum::NR_recvmsg => handle!(recvmsg),
            SyscallNum::NR_renameat => handle!(renameat),
            SyscallNum::NR_renameat2 => handle!(renameat2),
            SyscallNum::NR_rseq => handle!(rseq),
            SyscallNum::NR_rt_sigaction => handle!(rt_sigaction),
            SyscallNum::NR_rt_sigprocmask => handle!(rt_sigprocmask),
            SyscallNum::NR_sched_getparam => handle!(sched_getparam),
            SyscallNum::NR_sched_getscheduler => handle!(sched_getscheduler),
            SyscallNum::NR_sched_getaffinity => handle!(sched_getaffinity),
            SyscallNum::NR_sched_setparam => handle!(sched_setparam),
            SyscallNum::NR_sched_setaffinity => handle!(sched_setaffinity),
            SyscallNum::NR_sched_setscheduler => handle!(sched_setscheduler),
            SyscallNum::NR_select => handle!(select),
            SyscallNum::NR_sendmsg => handle!(sendmsg),
            SyscallNum::NR_sendto => handle!(sendto),
            SyscallNum::NR_setrlimit => handle!(setrlimit),
            SyscallNum::NR_set_robust_list => handle!(set_robust_list),
            SyscallNum::NR_set_tid_address => handle!(set_tid_address),
            SyscallNum::NR_setitimer => handle!(setitimer),
            SyscallNum::NR_setpgid => handle!(setpgid),
            SyscallNum::NR_setsid => handle!(setsid),
            SyscallNum::NR_setsockopt => handle!(setsockopt),
            SyscallNum::NR_shutdown => handle!(shutdown),
            SyscallNum::NR_sigaltstack => handle!(sigaltstack),
            SyscallNum::NR_socket => handle!(socket),
            SyscallNum::NR_socketpair => handle!(socketpair),
            SyscallNum::NR_statx => handle!(statx),
            SyscallNum::NR_symlinkat => handle!(symlinkat),
            SyscallNum::NR_sync_file_range => handle!(sync_file_range),
            SyscallNum::NR_syncfs => handle!(syncfs),
            SyscallNum::NR_sysinfo => handle!(sysinfo),
            SyscallNum::NR_tgkill => handle!(tgkill),
            SyscallNum::NR_timerfd_create => handle!(timerfd_create),
            SyscallNum::NR_timerfd_gettime => handle!(timerfd_gettime),
            SyscallNum::NR_timerfd_settime => handle!(timerfd_settime),
            SyscallNum::NR_tkill => handle!(tkill),
            SyscallNum::NR_uname => handle!(uname),
            SyscallNum::NR_unlink => handle!(unlink),
            SyscallNum::NR_unlinkat => handle!(unlinkat),
            SyscallNum::NR_utimensat => handle!(utimensat),
            SyscallNum::NR_vfork => handle!(vfork),
            SyscallNum::NR_waitid => handle!(waitid),
            SyscallNum::NR_wait4 => handle!(wait4),
            SyscallNum::NR_write => handle!(write),
            SyscallNum::NR_writev => handle!(writev),
            //
            // CUSTOM SHADOW-SPECIFIC SYSCALLS
            //
            x if ShadowSyscallNum::try_from(x).is_ok() => {
                match ShadowSyscallNum::try_from(x).expect("Conversion just succeeded above") {
                    ShadowSyscallNum::hostname_to_addr_ipv4 => {
                        handle!(shadow_hostname_to_addr_ipv4)
                    }
                    ShadowSyscallNum::shadow_yield => handle!(shadow_yield),
                }
            }
            //
            // SHIM-ONLY SYSCALLS
            //
            SyscallNum::NR_clock_gettime
            | SyscallNum::NR_gettimeofday
            | SyscallNum::NR_sched_yield
            | SyscallNum::NR_time => {
                panic!(
                    "Syscall {} ({}) should have been handled in the shim",
                    syscall_name, ctx.args.number,
                )
            }
            //
            // NATIVE LINUX-HANDLED SYSCALLS
            //
            SyscallNum::NR_access
            | SyscallNum::NR_chmod
            | SyscallNum::NR_chown
            | SyscallNum::NR_exit
            | SyscallNum::NR_getcwd
            | SyscallNum::NR_geteuid
            | SyscallNum::NR_getegid
            | SyscallNum::NR_getgid
            | SyscallNum::NR_getgroups
            | SyscallNum::NR_getresgid
            | SyscallNum::NR_getresuid
            | SyscallNum::NR_getuid
            | SyscallNum::NR_getxattr
            | SyscallNum::NR_lchown
            | SyscallNum::NR_lgetxattr
            | SyscallNum::NR_link
            | SyscallNum::NR_listxattr
            | SyscallNum::NR_llistxattr
            | SyscallNum::NR_lremovexattr
            | SyscallNum::NR_lsetxattr
            | SyscallNum::NR_lstat
            | SyscallNum::NR_madvise
            | SyscallNum::NR_mkdir
            | SyscallNum::NR_mknod
            | SyscallNum::NR_removexattr
            | SyscallNum::NR_rename
            | SyscallNum::NR_rmdir
            | SyscallNum::NR_rt_sigreturn
            | SyscallNum::NR_setfsgid
            | SyscallNum::NR_setfsuid
            | SyscallNum::NR_setgid
            | SyscallNum::NR_setregid
            | SyscallNum::NR_setresgid
            | SyscallNum::NR_setresuid
            | SyscallNum::NR_setreuid
            | SyscallNum::NR_setuid
            | SyscallNum::NR_setxattr
            | SyscallNum::NR_stat
            | SyscallNum::NR_statfs
            | SyscallNum::NR_symlink
            | SyscallNum::NR_truncate
            | SyscallNum::NR_utime
            | SyscallNum::NR_utimes => {
                log::trace!("Native syscall {} ({})", syscall_name, ctx.args.number);

                let rv = Err(SyscallError::Native);

                log_syscall_simple(
                    ctx.objs.process,
                    ctx.objs.process.strace_logging_options(),
                    ctx.objs.thread.id(),
                    syscall_name,
                    "...",
                    &rv,
                )
                .unwrap();

                rv
            }
            //
            // UNSUPPORTED SYSCALL
            //
            _ => {
                log_once_per_value_at_level!(
                    syscall_num,
                    SyscallNum,
                    log::Level::Warn,
                    log::Level::Debug,
                    "Detected unsupported syscall {} ({}) called from thread {} in process {} on host {}",
                    syscall_name,
                    ctx.args.number,
                    ctx.objs.thread.id(),
                    &*ctx.objs.process.plugin_name(),
                    ctx.objs.host.name(),
                );

                let rv = Err(Errno::ENOSYS.into());

                let (syscall_name, syscall_args) = match syscall_num.to_str() {
                    // log it in the form "poll(...)"
                    Some(syscall_name) => (syscall_name, Cow::Borrowed("...")),
                    // log it in the form "syscall(X, ...)"
                    None => ("syscall", Cow::Owned(format!("{}, ...", ctx.args.number))),
                };

                log_syscall_simple(
                    ctx.objs.process,
                    ctx.objs.process.strace_logging_options(),
                    ctx.objs.thread.id(),
                    syscall_name,
                    &syscall_args,
                    &rv,
                )
                .unwrap();

                rv
            }
        }
    }

    /// Internal helper that returns the `Descriptor` for the fd if it exists, otherwise returns
    /// EBADF.
    fn get_descriptor(
        descriptor_table: &DescriptorTable,
        fd: impl TryInto<DescriptorHandle>,
    ) -> Result<&Descriptor, linux_api::errno::Errno> {
        // check that fd is within bounds
        let fd = fd.try_into().or(Err(linux_api::errno::Errno::EBADF))?;

        match descriptor_table.get(fd) {
            Some(desc) => Ok(desc),
            None => Err(linux_api::errno::Errno::EBADF),
        }
    }

    /// Internal helper that returns the `Descriptor` for the fd if it exists, otherwise returns
    /// EBADF.
    fn get_descriptor_mut(
        descriptor_table: &mut DescriptorTable,
        fd: impl TryInto<DescriptorHandle>,
    ) -> Result<&mut Descriptor, linux_api::errno::Errno> {
        // check that fd is within bounds
        let fd = fd.try_into().or(Err(linux_api::errno::Errno::EBADF))?;

        match descriptor_table.get_mut(fd) {
            Some(desc) => Ok(desc),
            None => Err(linux_api::errno::Errno::EBADF),
        }
    }

    /// Run a legacy C syscall handler.
    fn legacy_syscall<T: From<SyscallReg>>(
        syscall: LegacySyscallFn,
        ctx: &mut SyscallContext,
    ) -> Result<T, SyscallError> {
        let rv: SyscallResult =
            unsafe { syscall(ctx.handler, std::ptr::from_ref(ctx.args)) }.into();

        rv.map(Into::into)
    }
}

impl std::ops::Drop for SyscallHandler {
    fn drop(&mut self) {
        #[cfg(feature = "perf_timers")]
        log::debug!(
            "Handled {} syscalls in {} seconds",
            self.num_syscalls,
            self.perf_duration_total.as_secs()
        );
        #[cfg(not(feature = "perf_timers"))]
        log::debug!("Handled {} syscalls", self.num_syscalls);

        if let Some(syscall_counter) = self.syscall_counter.as_mut() {
            // log the plugin thread specific counts
            log::debug!(
                "Thread {} syscall counts: {}",
                self.thread_id,
                syscall_counter,
            );

            // add up the counts at the worker level
            Worker::add_syscall_counts(syscall_counter);
        }

        unsafe { c::legacyfile_unref(self.epoll.ptr() as *mut std::ffi::c_void) };
    }
}

pub struct SyscallContext<'a, 'b> {
    pub objs: &'a ThreadContext<'b>,
    pub args: &'a SyscallArgs,
    handler: &'a mut SyscallHandler,
    /// If the syscall handler previously blocked, this holds the state we use
    /// to properly resume it.
    state: Option<PendingState>,
}

impl<'a, 'b> SyscallContext<'a, 'b> {
    /// Did the last syscall result in `SyscallError::Blocked`? If called from a
    /// syscall handler and this function returns `true`, then the current
    /// syscall is the same syscall that previously pending. For example, if
    /// currently running the `connect` syscall handler and this function
    /// returns `true`, then the previous syscall handler that ran was also
    /// `connect` and it returned `SyscallError::Blocked`.
    pub fn was_pending(&self) -> bool {
        self.state.is_some()
    }

    /// Returns true if this syscall invocation resulted in a pending condition,
    /// the pending condition had a timeout, and the timeout time is before or
    /// at the current time.
    pub fn did_timeout_expire(&self) -> bool {
        let Some(state) = &self.state else {
            return false;
        };

        let timeout = match &state.watcher {
            WatcherKind::Legacy(cond) => cond.timeout(),
            WatcherKind::Modern(watcher) => match *watcher.waking_event() {
                Some(WatchEvent::Timeout(timeout)) => Some(timeout),
                _ => None,
            },
        };

        timeout.is_some_and(|t| t <= Worker::current_time().unwrap())
    }

    pub fn pending_file(&self) -> Option<OpenFile> {
        self.state.as_ref().and_then(|x| match &x.watcher {
            WatcherKind::Legacy(cond) => cond.active_file().cloned(),
            WatcherKind::Modern(_) => x.open_file.clone(),
        })
    }
}

pub trait SyscallHandlerFn<T> {
    fn call(self, ctx: &mut SyscallContext) -> SyscallResult;
}

impl<F, E, T0> SyscallHandlerFn<()> for F
where
    F: Fn(&mut SyscallContext) -> Result<T0, E>,
    E: Into<SyscallError>,
    T0: Into<SyscallReg>,
{
    fn call(self, ctx: &mut SyscallContext) -> SyscallResult {
        self(ctx).map(Into::into).map_err(Into::into)
    }
}

impl<F, E, T0, T1> SyscallHandlerFn<(T1,)> for F
where
    F: Fn(&mut SyscallContext, T1) -> Result<T0, E>,
    E: Into<SyscallError>,
    T0: Into<SyscallReg>,
    T1: From<SyscallReg>,
{
    fn call(self, ctx: &mut SyscallContext) -> SyscallResult {
        self(ctx, ctx.args.get(0).into())
            .map(Into::into)
            .map_err(Into::into)
    }
}

impl<F, E, T0, T1, T2> SyscallHandlerFn<(T1, T2)> for F
where
    F: Fn(&mut SyscallContext, T1, T2) -> Result<T0, E>,
    E: Into<SyscallError>,
    T0: Into<SyscallReg>,
    T1: From<SyscallReg>,
    T2: From<SyscallReg>,
{
    fn call(self, ctx: &mut SyscallContext) -> SyscallResult {
        self(ctx, ctx.args.get(0).into(), ctx.args.get(1).into())
            .map(Into::into)
            .map_err(Into::into)
    }
}

impl<F, E, T0, T1, T2, T3> SyscallHandlerFn<(T1, T2, T3)> for F
where
    F: Fn(&mut SyscallContext, T1, T2, T3) -> Result<T0, E>,
    E: Into<SyscallError>,
    T0: Into<SyscallReg>,
    T1: From<SyscallReg>,
    T2: From<SyscallReg>,
    T3: From<SyscallReg>,
{
    fn call(self, ctx: &mut SyscallContext) -> SyscallResult {
        self(
            ctx,
            ctx.args.get(0).into(),
            ctx.args.get(1).into(),
            ctx.args.get(2).into(),
        )
        .map(Into::into)
        .map_err(Into::into)
    }
}

impl<F, E, T0, T1, T2, T3, T4> SyscallHandlerFn<(T1, T2, T3, T4)> for F
where
    F: Fn(&mut SyscallContext, T1, T2, T3, T4) -> Result<T0, E>,
    E: Into<SyscallError>,
    T0: Into<SyscallReg>,
    T1: From<SyscallReg>,
    T2: From<SyscallReg>,
    T3: From<SyscallReg>,
    T4: From<SyscallReg>,
{
    fn call(self, ctx: &mut SyscallContext) -> SyscallResult {
        self(
            ctx,
            ctx.args.get(0).into(),
            ctx.args.get(1).into(),
            ctx.args.get(2).into(),
            ctx.args.get(3).into(),
        )
        .map(Into::into)
        .map_err(Into::into)
    }
}

impl<F, E, T0, T1, T2, T3, T4, T5> SyscallHandlerFn<(T1, T2, T3, T4, T5)> for F
where
    F: Fn(&mut SyscallContext, T1, T2, T3, T4, T5) -> Result<T0, E>,
    E: Into<SyscallError>,
    T0: Into<SyscallReg>,
    T1: From<SyscallReg>,
    T2: From<SyscallReg>,
    T3: From<SyscallReg>,
    T4: From<SyscallReg>,
    T5: From<SyscallReg>,
{
    fn call(self, ctx: &mut SyscallContext) -> SyscallResult {
        self(
            ctx,
            ctx.args.get(0).into(),
            ctx.args.get(1).into(),
            ctx.args.get(2).into(),
            ctx.args.get(3).into(),
            ctx.args.get(4).into(),
        )
        .map(Into::into)
        .map_err(Into::into)
    }
}

impl<F, E, T0, T1, T2, T3, T4, T5, T6> SyscallHandlerFn<(T1, T2, T3, T4, T5, T6)> for F
where
    F: Fn(&mut SyscallContext, T1, T2, T3, T4, T5, T6) -> Result<T0, E>,
    E: Into<SyscallError>,
    T0: Into<SyscallReg>,
    T1: From<SyscallReg>,
    T2: From<SyscallReg>,
    T3: From<SyscallReg>,
    T4: From<SyscallReg>,
    T5: From<SyscallReg>,
    T6: From<SyscallReg>,
{
    fn call(self, ctx: &mut SyscallContext) -> SyscallResult {
        self(
            ctx,
            ctx.args.get(0).into(),
            ctx.args.get(1).into(),
            ctx.args.get(2).into(),
            ctx.args.get(3).into(),
            ctx.args.get(4).into(),
            ctx.args.get(5).into(),
        )
        .map(Into::into)
        .map_err(Into::into)
    }
}

mod export {
    use crate::host::host::Host;
    use crate::host::process::Process;
    use crate::host::thread::Thread;

    use super::*;

    /// Returns a pointer to the current running host. The returned pointer is invalidated the next
    /// time the worker switches hosts. Rust syscall handlers should get the host from the
    /// [`SyscallContext`] instead.
    #[unsafe(no_mangle)]
    pub extern "C-unwind" fn rustsyscallhandler_getHost(sys: *const SyscallHandler) -> *const Host {
        let sys = unsafe { sys.as_ref() }.unwrap();
        Worker::with_active_host(|h| {
            assert_eq!(h.id(), sys.host_id);
            std::ptr::from_ref(h)
        })
        .unwrap()
    }

    /// Returns a pointer to the current running process. The returned pointer is invalidated the
    /// next time the worker switches processes. Rust syscall handlers should get the process from
    /// the [`SyscallContext`] instead.
    #[unsafe(no_mangle)]
    pub extern "C-unwind" fn rustsyscallhandler_getProcess(
        sys: *const SyscallHandler,
    ) -> *const Process {
        let sys = unsafe { sys.as_ref() }.unwrap();
        Worker::with_active_process(|p| {
            assert_eq!(p.id(), sys.process_id);
            std::ptr::from_ref(p)
        })
        .unwrap()
    }

    /// Returns a pointer to the current running thread. The returned pointer is invalidated the
    /// next time the worker switches threads. Rust syscall handlers should get the thread from the
    /// [`SyscallContext`] instead.
    #[unsafe(no_mangle)]
    pub extern "C-unwind" fn rustsyscallhandler_getThread(
        sys: *const SyscallHandler,
    ) -> *const Thread {
        let sys = unsafe { sys.as_ref() }.unwrap();
        Worker::with_active_thread(|t| {
            assert_eq!(t.id(), sys.thread_id);
            std::ptr::from_ref(t)
        })
        .unwrap()
    }

    #[unsafe(no_mangle)]
    pub extern "C-unwind" fn rustsyscallhandler_didListenTimeoutExpire(
        sys: *const SyscallHandler,
    ) -> bool {
        let sys = unsafe { sys.as_ref() }.unwrap();
        if let State::Running(did_timeout_expire) = &sys.state {
            *did_timeout_expire
        } else {
            false
        }
    }

    #[unsafe(no_mangle)]
    pub extern "C-unwind" fn rustsyscallhandler_getEpoll(
        sys: *const SyscallHandler,
    ) -> *mut c::Epoll {
        let sys = unsafe { sys.as_ref() }.unwrap();
        sys.epoll.ptr()
    }
}
