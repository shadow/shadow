use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Weak};

use atomic_refcell::AtomicRefCell;
use linux_api::signal::Signal;
use shadow_shim_helper_rs::emulated_time::EmulatedTime;
use shadow_shim_helper_rs::simulation_time::SimulationTime;

use crate::core::work::task::TaskRef;
use crate::core::worker::Worker;
use crate::host::descriptor::listener::{StateListenHandle, StateListenerFilter};
use crate::host::descriptor::{File, FileSignals, FileState, OpenFile};
use crate::host::futex_table::{Futex, FutexListenHandle};
use crate::host::host::Host;
use crate::host::process::ProcessId;
use crate::host::thread::ThreadId;
use crate::host::timer::Timer;

/// An event holds an object that can be watched for state changes.
#[derive(Debug)]
pub enum WatchEvent {
    /// A file event is considered ready when the state of the file intersects
    /// with the state configured here.
    File(File, FileState),
    /// A futex is always ready when "woken" (when its listener is triggered).
    Futex(Futex),
    /// An open file event is considered ready when the state of its inner file
    /// intersects with the state configured here.
    OpenFile(OpenFile, FileState),
    /// A signal event is ready when a signal is delivered via an interrupt.
    Signal,
    /// A timeout event is ready when the configured absolute time is reached.
    Timeout(EmulatedTime),
}

/// Holds the event we are watching (the object and the state that will activate
/// a notification), and a handle for a facility used for listening for state
/// changes.
///
/// For most watches, we need to store the handle to maintain an active
/// listener. For example, for [`File`] and [`OpenFile`], dropping the
/// [`StateListenHandle`] will deregister the listener.
//
// Typically we'll want to keep the variants here consistent with the
// `WatchEvent` variants.
#[derive(Debug)]
enum Watch {
    File(File, FileState, #[allow(dead_code)] StateListenHandle),
    Futex(Futex, #[allow(dead_code)] FutexListenHandle),
    OpenFile(OpenFile, FileState, #[allow(dead_code)] StateListenHandle),
    Signal,
    Timeout(EmulatedTime, Timer),
}

impl Watch {
    /// If the underlying watch object indicates that a notification should be
    /// triggered, this returns the subset of the registered state that is
    /// currently ready (e.g., the intersection of the watched state and the
    /// current state) as a [`WatchEvent`]. Otherwise, returns [`None`] if this
    /// watch object is not ready.
    fn ready_event(&self, host: &Host, pid: ProcessId, tid: ThreadId) -> Option<WatchEvent> {
        match self {
            Watch::File(file, state, _) => {
                let ready = file.borrow().state().intersection(*state);
                (!ready.is_empty()).then_some(WatchEvent::File(file.clone(), ready))
            }
            Watch::Futex(futex, _) => Some(WatchEvent::Futex(futex.clone())),
            Watch::OpenFile(ofile, state, _) => {
                let ready = ofile.inner_file().borrow().state().intersection(*state);
                (!ready.is_empty()).then_some(WatchEvent::OpenFile(ofile.clone(), ready))
            }
            Watch::Signal => {
                // TODO: could this be made simpler by adding a signal event
                // source that we could subscribe to with a listener?
                let proc = host.process_borrow(pid)?;
                let proc = proc.borrow(host.root());
                let thread = proc.thread_borrow(tid)?;
                let thread = thread.borrow(host.root());
                let shm = host.shim_shmem_lock_borrow().unwrap();
                thread
                    .unblocked_signal_pending(&proc, &shm)
                    .then_some(WatchEvent::Signal)
            }
            Watch::Timeout(t, timer) => {
                (timer.expiration_count() > 0).then_some(WatchEvent::Timeout(*t))
            }
        }
    }
}

/// A collection of events to be watched for state changes.
#[derive(Debug)]
pub struct WatchList {
    events: Vec<WatchEvent>,
}

impl From<WatchEvent> for WatchList {
    fn from(event: WatchEvent) -> Self {
        Self {
            events: vec![event],
        }
    }
}

impl FromIterator<WatchEvent> for WatchList {
    fn from_iter<I: IntoIterator<Item = WatchEvent>>(iter: I) -> Self {
        Self {
            events: iter.into_iter().collect(),
        }
    }
}

impl WatchList {
    /// Creates an empty collection of [`WatchEvent`] objects.
    pub fn new() -> Self {
        Self { events: Vec::new() }
    }

    /// Adds the given event to the collection.
    pub fn push(&mut self, event: WatchEvent) {
        self.events.push(event);
    }

    /// Convenience builder function to add a [`WatchEvent::File`] to the
    /// collection. When armed, a notification will be triggered when any bits
    /// of the given state become ready on the given file.
    pub fn with_file(mut self, file: File, state: FileState) -> Self {
        self.push(WatchEvent::File(file, state));
        self
    }

    /// Convenience builder function to add a [`WatchEvent::Futex`] to the
    /// collection. When armed, a notification will be triggered when the futex
    /// is woken by another thread.
    pub fn with_futex(mut self, futex: Futex) -> Self {
        self.push(WatchEvent::Futex(futex));
        self
    }

    /// Convenience builder function to add a [`WatchEvent::OpenFile`] to the
    /// collection. When armed, a notification will be triggered when any bits
    /// of the given state become ready on the given file.
    pub fn with_open_file(mut self, open_file: OpenFile, state: FileState) -> Self {
        self.push(WatchEvent::OpenFile(open_file, state));
        self
    }

    /// Convenience builder function to add a [`WatchEvent::Signal`] to the
    /// collection. When armed, a notification will be triggered when any signal
    /// is delivered via [`Watcher::interrupt`].
    pub fn with_signal(mut self) -> Self {
        self.push(WatchEvent::Signal);
        self
    }

    /// Convenience builder function to add a [`WatchEvent::Timeout`] to the
    /// collection. When armed, a notification will be triggered when the given
    /// absolute time is reached.
    pub fn with_timeout(mut self, notify_at: EmulatedTime) -> Self {
        self.push(WatchEvent::Timeout(notify_at));
        self
    }

    /// Converts the configured [`WatchList`] into an armed [`Watcher`] by
    /// adding listeners to each of the list's underlying objects and arranging
    /// to call the `notify_fn` callback function when any of the configured
    /// events occur (e.g., a configured file state flips from OFF to ON, or a
    /// configured timeout expires).
    ///
    /// The listeners and callback function mechanism stays active until the
    /// returned watcher is dropped. To disarm the watcher, deregister its
    /// listeners, and prevent any future notifications, simply drop the
    /// returned watcher instance.
    pub fn arm<F>(self, host: &Host, pid: ProcessId, tid: ThreadId, notify_fn: F) -> Watcher
    where
        F: Fn(&Host, WatchEvent) + Send + Sync + 'static,
    {
        // Immediately create an empty inner so we can get a weak ref to it,
        // which we'll then use when configuring the listeners.
        let inner = Arc::new(AtomicRefCell::new(Inner::new(pid, tid, notify_fn)));

        // Configure a listener for each registered event. We use the index into
        // the Inner watches vec as the key so that when the listener notifies
        // us of a state change, we know which watch it corresponds to.
        for (i, event) in self.events.into_iter().enumerate() {
            // Get a weak ref, so that if a listener notifies us after the
            // watcher is already dropped, we can ignore it.
            let weak = Arc::downgrade(&inner);

            log::trace!("Arming event {event:?} at index {i}");

            let watch = match event {
                WatchEvent::File(file, state) => {
                    let handle = file.borrow_mut().add_listener(
                        state,
                        FileSignals::empty(),
                        StateListenerFilter::OffToOn,
                        move |_, _, _, _| Inner::notified(&weak, i),
                    );
                    Watch::File(file, state, handle)
                }
                WatchEvent::Futex(futex) => {
                    let handle = futex.add_oneshot_listener(move |_| Inner::notified(&weak, i));
                    Watch::Futex(futex, handle)
                }
                WatchEvent::OpenFile(ofile, state) => {
                    let handle = ofile.inner_file().borrow_mut().add_listener(
                        state,
                        FileSignals::empty(),
                        StateListenerFilter::OffToOn,
                        move |_, _, _, _| Inner::notified(&weak, i),
                    );
                    Watch::OpenFile(ofile, state, handle)
                }
                // TODO: add a new SignalEventSource type to threads so we can
                // register listeners and treat it like any other async watch
                // event.
                WatchEvent::Signal => Watch::Signal,
                WatchEvent::Timeout(instant) => {
                    let mut handle = Timer::new(move |_| Inner::notified(&weak, i));
                    handle.arm(host, instant, None);
                    Watch::Timeout(instant, handle)
                }
            };

            inner.borrow_mut().push(watch, i);
        }

        Watcher::new(inner)
    }
}

/// A watcher holds active listeners for a collection of watch objects, and
/// triggers the configured notification callback when one of the events becomes
/// ready.
///
/// New watchers are created by first building a [`WatchList`] of events and
/// then arming it with [`WatchList::arm`].
///
/// A watcher should be dropped to disarm it, deregister its listeners, and
/// prevent any future notifications.
#[derive(Debug)]
pub struct Watcher {
    inner: Arc<AtomicRefCell<Inner>>,
}

impl Watcher {
    fn new(inner: Arc<AtomicRefCell<Inner>>) -> Self {
        Self { inner }
    }

    /// Manually deliver a signal for all configured [`WatchEvent::Signal`]
    /// events.
    ///
    /// TODO: it might be possible to remove this function if each thread holds
    /// a source of signal events that allows us to add listeners (similar to
    /// how file state listeners work).
    pub fn interrupt(&self, _host: &Host, _signal: Signal) {
        // Get the indices of the signal-type watches.
        let target_indices: Vec<usize> = self
            .inner
            .borrow()
            .watches
            .iter()
            .enumerate()
            .filter_map(|(i, watch)| matches!(watch, Watch::Signal).then_some(i))
            .collect();

        // Deliver a notification for each signal index.
        for index in target_indices {
            let weak = Arc::downgrade(&self.inner);
            Inner::notified(&weak, index);
        }
    }
}

struct Inner {
    // Needed to support checking unblocked signals.
    pid: ProcessId,
    // Needed to support checking unblocked signals.
    tid: ThreadId,
    // The events we are watching for.
    watches: Vec<Watch>,
    // Indices of watches whose listeners notified us of a state change, but we
    // have not yet checked them for their readiness.
    dirty: VecDeque<usize>,
    // True if we have scheduled a task for executing a notify callback, but
    // that task has not run yet.
    is_notify_pending: bool,
    // The configured notify function to call when a configured event occurs.
    // This is an option so we execute it without holding a borrow of the parent
    // struct (by taking it, executing it, and then resinserting it).
    notify_fn: Option<NotifyFn>,
}

// Alias to reduce complexity (i.e., to keep clippy happy).
type NotifyFn = Arc<dyn Fn(&Host, WatchEvent) + Send + Sync>;

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("Inner")
            .field("pid", &self.pid)
            .field("tid", &self.tid)
            .field("watches", &self.watches)
            .field("dirty", &self.dirty)
            .field("is_notify_pending", &self.is_notify_pending)
            .field("notify_fn", &"<opaque fn()>")
            .finish()
    }
}

impl Inner {
    fn new<F>(pid: ProcessId, tid: ThreadId, notify_fn: F) -> Self
    where
        F: Fn(&Host, WatchEvent) + Send + Sync + 'static,
    {
        Self {
            pid,
            tid,
            watches: Vec::new(),
            dirty: VecDeque::new(),
            is_notify_pending: false,
            notify_fn: Some(Arc::new(notify_fn)),
        }
    }

    fn push(&mut self, watch: Watch, index: usize) {
        // Ensure this watch will be accessible at the given index.
        assert_eq!(index, self.watches.len());
        self.watches.push(watch);
    }

    /// This function is called by a configured listener, to notify us that the
    /// state that we are listening for has become ready. The index tells us
    /// which specific watch the event corresponds to.
    fn notified(weak_self: &Weak<AtomicRefCell<Self>>, index: usize) {
        let Some(inner) = weak_self.upgrade() else {
            // The watcher was dropped. That's OK, this becomes a no-op.
            return;
        };

        // For now just mark the index as dirty, we'll double-check its
        // readiness "just in time" before calling the notify_fn later.
        let mut inner = inner.borrow_mut();
        assert!(index < inner.watches.len());
        inner.dirty.push_back(index);

        log::trace!(
            "Listener notified watch {index}: {:?}",
            inner.watches[index]
        );

        // Schedule a task to execute the configured notify_fn, unless we aleady
        // did and we're waiting for the host scheduler to run it.
        if !inner.is_notify_pending {
            let weak = weak_self.clone();

            let task = TaskRef::new(move |host| Self::notify(&weak, host));
            Worker::with_active_host(|host| {
                host.schedule_task_with_delay(task, SimulationTime::ZERO)
            })
            .unwrap();

            inner.is_notify_pending = true;
        }
    }

    /// This function is called by the host scheduler at our request. It
    /// signifies that we should call the configured notify_fn as long as the
    /// events that were triggered by our listeners are still ready.
    fn notify(weak_self: &Weak<AtomicRefCell<Self>>, host: &Host) {
        log::trace!("notify() has been invoked.");
        loop {
            // Take care not to hold any borrows while we execute the configured
            // notify_fn callback.
            let maybe_notify = {
                let Some(inner) = weak_self.upgrade() else {
                    log::trace!("notify() returning because watcher was dropped");
                    // The watcher was dropped. That's OK, this becomes a no-op.
                    return;
                };

                // The notify task is running **now**, so its no longer pending.
                let mut inner = inner.borrow_mut();
                inner.is_notify_pending = false;

                // Double check the dirty watch indices one at a time.
                let Some(index) = inner.dirty.pop_front() else {
                    log::trace!("notify() returning with no remaining pending watches");
                    // None of the watches are ready anymore, keep waiting.
                    return;
                };

                assert!(index < inner.watches.len());

                if let Some(event) = inner.watches[index].ready_event(host, inner.pid, inner.tid) {
                    log::trace!("Watch {index} has ready event {event:?}.");
                    // We should execute the notify_fn.
                    Some((inner.notify_fn.take().unwrap(), event))
                } else {
                    log::trace!("Watch {index} is not ready");
                    None
                }
            };

            // We're not holding any borrows here.
            if let Some((notify_fn, event)) = maybe_notify {
                log::trace!("Calling notify for event {event:?}");
                notify_fn(host, event);
                log::trace!("Notify returned");

                // The watcher might have been dropped during the callback. If
                // it hasn't been dropped yet, store the notify_fn so we can
                // call it again if needed.
                if let Some(inner) = weak_self.upgrade() {
                    inner.borrow_mut().notify_fn = Some(notify_fn);
                };
            }
        }
    }
}

/// A watcher that waits for one of a collection of events to occur, and then
/// wakes up a thread by resuming the host. The event that caused the wakeup is
/// accessible during the resume operation.
///
/// You can simply drop this watcher to disarm it: doing so will effectively
/// cancel all configured event notifications, turning them into no-ops and
/// stopping all future wakeups from this instance.
#[derive(Debug)]
pub struct ThreadWakeupWatcher {
    /// The underlying watcher that is armed on the configured events.
    watcher: Watcher,
    /// A mutable cell to store the event that caused the wakeup so that it is
    /// accessible during the resume operation. This allows us to store the
    /// waking event without the callback owning a reference to the parent.
    waking_event: Arc<AtomicRefCell<Option<WatchEvent>>>,
}

impl ThreadWakeupWatcher {
    /// Creates and arms a watcher with the given events. When one of those
    /// events cause a wakeup, we arrange to store the waking event and then
    /// wake up the thread by calling [`Host::resume()`].
    ///
    /// Drop the watcher to disarm it and cancel all future wakeups.
    pub fn new(host: &Host, pid: ProcessId, tid: ThreadId, events: WatchList) -> Self {
        let event_cell = Arc::new(AtomicRefCell::new(None));
        let weak_event_cell = Arc::downgrade(&event_cell);

        let watcher = events.arm(host, pid, tid, move |host, event| {
            Self::notify(&weak_event_cell, host, pid, tid, event)
        });

        Self {
            watcher,
            waking_event: event_cell,
        }
    }

    /// The callback called by the inner [`Watcher`] when one of the configured
    /// events causes a wakeup.
    fn notify(
        weak_event_cell: &Weak<AtomicRefCell<Option<WatchEvent>>>,
        host: &Host,
        pid: ProcessId,
        tid: ThreadId,
        event: WatchEvent,
    ) {
        // Store the waking event without holding the borrow.
        if let Some(waking_event) = weak_event_cell.upgrade() {
            *waking_event.borrow_mut() = Some(event);
        } else {
            // The watcher was dropped.
            return;
        }

        // Wake up the thread.
        host.resume(pid, tid);

        // Clear the waking event if the watcher hasn't been dropped yet.
        if let Some(waking_event) = weak_event_cell.upgrade() {
            *waking_event.borrow_mut() = None;
        }
    }

    /// If we are currently running a [`Host::resume()`] operation, returns the
    /// event that caused the wakeup. Otherwise, returns [`None`].
    pub fn waking_event(&self) -> impl Deref<Target = Option<WatchEvent>> {
        self.waking_event.borrow()
    }
}

impl Deref for ThreadWakeupWatcher {
    type Target = Watcher;

    fn deref(&self) -> &Self::Target {
        &self.watcher
    }
}

impl DerefMut for ThreadWakeupWatcher {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.watcher
    }
}
