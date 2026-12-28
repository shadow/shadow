//! An event/listener framework to allow listeners to subscribe to event sources.
//!
//! To prevent recursive events (events which trigger new events) from leading to two listeners
//! attempting to mutate the same state simultaneously, an event queue is used to defer new events
//! until the current event has finished running.

use std::collections::VecDeque;
use std::num::Wrapping;
use std::sync::{Arc, Weak};

use atomic_refcell::AtomicRefCell;

/// A queue of events (functions/closures) which when run can add their own events to the queue.
/// This allows events to be deferred and run later.
#[allow(clippy::type_complexity)]
pub struct CallbackQueue(VecDeque<Box<dyn FnOnce(&mut Self)>>);

impl CallbackQueue {
    /// Create an empty event queue.
    pub fn new() -> Self {
        Self(VecDeque::new())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Add an event to the queue.
    pub fn add(&mut self, f: impl FnOnce(&mut Self) + 'static) {
        self.0.push_back(Box::new(f));
    }

    /// Process all of the events in the queue (and any new events that are generated).
    pub fn run(&mut self) {
        // loop until there are no more events
        let mut count = 0;
        while let Some(f) = self.0.pop_front() {
            // run the event and allow it to add new events
            (f)(self);

            count += 1;
            if count == 10_000 {
                log::trace!("Possible infinite loop of event callbacks.");
            } else if count == 10_000_000 {
                log::warn!("Very likely an infinite loop of event callbacks.");
            }
        }
    }

    /// A convenience function to create a [CallbackQueue], allow the caller to add events, and
    /// process them all before returning.
    fn queue_and_run<F, U>(f: F) -> U
    where
        F: FnOnce(&mut Self) -> U,
    {
        let mut cb_queue = Self::new();
        let rv = (f)(&mut cb_queue);
        cb_queue.run();
        rv
    }

    /// A convenience function to create a [CallbackQueue], allow the caller to add events, and
    /// process them all before returning.
    ///
    /// This also has the side-effect of ensuring that a global thread-local queue is configured for
    /// C code using
    /// [`with_global_cb_queue`](crate::utility::legacy_callback_queue::with_global_cb_queue). We do
    /// this for convenience and to help prevent bugs where we forget to call
    /// `with_global_cb_queue`. Ideally we'd like to remove this side-effect as we remove more C
    /// code from Shadow.
    ///
    /// TODO: Once we have removed C file objects, remove this function and make
    /// `Self::queue_and_run` public.
    pub fn queue_and_run_with_legacy<F, U>(f: F) -> U
    where
        F: FnOnce(&mut Self) -> U,
    {
        crate::utility::legacy_callback_queue::with_global_cb_queue(|| Self::queue_and_run(f))
    }
}

impl Default for CallbackQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CallbackQueue {
    fn drop(&mut self) {
        // don't show the following warning message if panicking
        if std::thread::panicking() {
            return;
        }

        if !self.is_empty() {
            // panic in debug builds since the backtrace will be helpful for debugging
            warn_and_debug_panic!("Dropping EventQueue while it still has events pending.");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
struct HandleId(u32);

#[derive(Debug)]
#[must_use = "Stops listening when the handle is dropped"]
/// A handle is used to stop listening for events. The listener will not receive
/// events after the handle is dropped, or
/// [`stop_listening()`](Self::stop_listening) is called.
pub struct Handle<T> {
    id: HandleId,
    source: Weak<AtomicRefCell<EventSourceInner<T>>>,
}

impl<T> Handle<T> {
    fn new(id: HandleId, source: Weak<AtomicRefCell<EventSourceInner<T>>>) -> Self {
        Self { id, source }
    }

    /// Stop listening for new events. Equivalent to dropping the handle.
    pub fn stop_listening(self) {}
}

impl<T> Drop for Handle<T> {
    fn drop(&mut self) {
        if let Some(x) = self.source.upgrade() {
            x.borrow_mut().remove_listener(self.id);
        }
    }
}

/// A type alias to reduce type complexity.
type ListenFn<T> = Arc<dyn Fn(T, &mut CallbackQueue) + Send + Sync>;

/// A type alias to reduce type complexity.
type ListenOnceFn<T> = Box<dyn FnOnce(T, &mut CallbackQueue) + Send + Sync>;

/// A callback function for issuing notifications to listeners.
enum Listener<T> {
    /// Can be invoked repeatedly, so it remains in the listener queue until it
    /// is removed (its listener handle is dropped).
    Persistent(ListenFn<T>),
    /// Can only be invoked at most once, after which it is removed from the
    /// listener queue. (It may also be removed before being invoked if its
    /// listener handle is dropped).
    Oneshot(ListenOnceFn<T>),
}

impl<T> std::fmt::Debug for Listener<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Persistent(_) => f.debug_tuple("Persistent").field(&"<Fn>").finish(),
            Self::Oneshot(_) => f.debug_tuple("Oneshot").field(&"<FnOnce>").finish(),
        }
    }
}

/// Emits events to subscribed listeners.
#[derive(Debug)]
pub struct EventSource<T> {
    inner: Arc<AtomicRefCell<EventSourceInner<T>>>,
}

impl<T> EventSource<T> {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(AtomicRefCell::new(EventSourceInner::new())),
        }
    }

    /// Deprecated: use `add_persistent_listener` which is equivalent.
    pub fn add_listener(
        &mut self,
        notify_fn: impl Fn(T, &mut CallbackQueue) + Send + Sync + 'static,
    ) -> Handle<T> {
        self.add_persistent_listener(notify_fn)
    }

    /// Adds a listener (a callback function) that will be called when an event
    /// occurs on this source (i.e., one of its `notify_*_listeners` functions
    /// is called).
    ///
    /// The listener will be _persistent_; it will stay subscribed even after it
    /// is notified (the callback function is invoked), allowing for repeated
    /// notifications.
    ///
    /// The listener is safely removed when the returned handle is dropped,
    /// cancelling all future notifications.
    pub fn add_persistent_listener(
        &mut self,
        notify_fn: impl Fn(T, &mut CallbackQueue) + Send + Sync + 'static,
    ) -> Handle<T> {
        let weak = Arc::downgrade(&self.inner);
        let listener = Listener::Persistent(Arc::new(notify_fn));
        self.inner.borrow_mut().add_listener(weak, listener)
    }

    /// Adds a listener (a callback function) that will be called when an event
    /// occurs on this source (i.e., one of its `notify_*_listeners` functions
    /// is called).
    ///
    /// The listener will be _non-persistent_; it will be removed after it is
    /// notified (the callback function is invoked), meaning it can only receive
    /// at most one notification.
    ///
    /// The listener is safely removed when the returned handle is dropped,
    /// cancelling all future notifications.
    pub fn add_oneshot_listener(
        &mut self,
        notify_fn: impl FnOnce(T, &mut CallbackQueue) + Send + Sync + 'static,
    ) -> Handle<T> {
        let weak = Arc::downgrade(&self.inner);
        let listener = Listener::Oneshot(Box::new(notify_fn));
        self.inner.borrow_mut().add_listener(weak, listener)
    }

    /// Returns the current number of registered listeners.
    ///
    /// A listener is no longer registered after its handle is dropped.
    /// Additionally, oneshot listeners are no longer registered after they have
    /// been notified.
    pub fn len(&self) -> usize {
        self.inner.borrow().len()
    }

    /// Returns true if there are no remaining registered listeners.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T> Default for EventSource<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy + 'static> EventSource<T> {
    /// Deprecated: use `notify_all_listeners` which is equivalent.
    pub fn notify_listeners(&mut self, message: T, cb_queue: &mut CallbackQueue) {
        self.notify_all_listeners(message, cb_queue);
    }

    /// Notify registered listeners that an event has occurred on this source by
    /// queuing their callback function invocations in the callback queue.
    ///
    /// The notification is broadcast to all currently registered listeners.
    ///
    /// Returns the number of callback functions added to the queue.
    pub fn notify_all_listeners(&mut self, message: T, cb_queue: &mut CallbackQueue) -> usize {
        self.inner
            .borrow_mut()
            .notify_all_listeners(message, cb_queue)
    }

    /// Notify registered listeners that an event has occurred on this source by
    /// queuing their callback function invocations in the callback queue.
    ///
    /// The notification is multicast to notify at most `count` currently
    /// registered listeners. (Use `count=1`` for a unicast notification.)
    ///
    /// Returns the number of callback functions added to the queue.
    pub fn notify_many_listeners(
        &mut self,
        count: usize,
        message: T,
        cb_queue: &mut CallbackQueue,
    ) -> usize {
        self.inner
            .borrow_mut()
            .notify_many_listeners(count, message, cb_queue)
    }
}

#[derive(Debug)]
struct EventSourceInner<T> {
    // we use VecDeque for fairness in case `notify_many_listeners` is used to
    // notify a subset of our listeners.
    listeners: VecDeque<(HandleId, Listener<T>)>,
    next_id: Wrapping<u32>,
}

impl<T> EventSourceInner<T> {
    fn new() -> Self {
        Self {
            listeners: VecDeque::new(),
            next_id: Wrapping(0),
        }
    }

    fn get_unused_id(&mut self) -> HandleId {
        // It's very unlikely that there will be collisions, but we loop anyways since we
        // don't care about worst-case performance here.
        loop {
            let id = HandleId(self.next_id.0);
            self.next_id += Wrapping(1);

            if !self.listeners.iter().any(|x| x.0 == id) {
                break id;
            }
        }
    }

    fn add_listener(
        &mut self,
        inner: std::sync::Weak<AtomicRefCell<Self>>,
        listener: Listener<T>,
    ) -> Handle<T> {
        let handle_id = self.get_unused_id();

        self.listeners.push_back((handle_id, listener));

        Handle::new(handle_id, inner)
    }

    fn remove_listener(&mut self, id: HandleId) {
        // Use `if let Some` because a Oneshot listener may have already been
        // removed (if its notify fn was invoked before its Handle is dropped).
        if let Some(pos) = self.listeners.iter().position(|x| x.0 == id) {
            self.listeners.remove(pos);
        }
    }

    fn len(&self) -> usize {
        self.listeners.len()
    }
}

impl<T: Copy + 'static> EventSourceInner<T> {
    fn notify_all_listeners(&mut self, message: T, cb_queue: &mut CallbackQueue) -> usize {
        self.notify_many_listeners(self.len(), message, cb_queue)
    }

    fn notify_many_listeners(
        &mut self,
        count: usize,
        message: T,
        cb_queue: &mut CallbackQueue,
    ) -> usize {
        // We can't notify more listeners than we have.
        let to_notify = count.min(self.listeners.len());

        for _ in 0..to_notify {
            let (id, l) = self.listeners.pop_front().expect("queue has len() items");

            match l {
                // Retain the listener, but rotate it for fairness.
                Listener::Persistent(notify_fn) => {
                    self.listeners
                        .push_back((id, Listener::Persistent(notify_fn.clone())));
                    cb_queue.add(move |cbq| (notify_fn)(message, cbq));
                }
                // The listener is removed.
                Listener::Oneshot(notify_fn) => {
                    cb_queue.add(move |cbq| (notify_fn)(message, cbq));
                }
            }
        }

        to_notify
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_eventqueue() {
        let counter = Arc::new(AtomicRefCell::new(0u32));
        let counter_clone = Arc::clone(&counter);

        let mut source = EventSource::new();

        let handle = source.add_listener(move |inc, _| {
            *counter_clone.borrow_mut() += inc;
        });

        CallbackQueue::queue_and_run(|queue| source.notify_listeners(1, queue));
        CallbackQueue::queue_and_run(|queue| source.notify_listeners(3, queue));

        handle.stop_listening();

        CallbackQueue::queue_and_run(|queue| source.notify_listeners(5, queue));
        CallbackQueue::queue_and_run(|queue| source.notify_listeners(7, queue));

        assert_eq!(*counter.borrow(), 4);
    }

    #[test]
    fn test_persistent_listener() {
        let counter = Arc::new(AtomicRefCell::new(0u32));
        let mut source = EventSource::new();

        let handle = {
            let counter_clone = Arc::clone(&counter);
            source.add_persistent_listener(move |inc, _| {
                *counter_clone.borrow_mut() += inc;
            })
        };
        assert_eq!(source.len(), 1);

        let notified = CallbackQueue::queue_and_run(|queue| source.notify_all_listeners(1, queue));
        assert_eq!(notified, 1);
        assert_eq!(source.len(), 1);
        assert_eq!(*counter.borrow(), 1); // increment by 1

        let notified = CallbackQueue::queue_and_run(|queue| source.notify_all_listeners(3, queue));
        assert_eq!(notified, 1);
        assert_eq!(*counter.borrow(), 4); // increment by 3

        // Dropping the handle before the next notify should stop future notifications.
        drop(handle);
        assert_eq!(source.len(), 0);

        let notified = CallbackQueue::queue_and_run(|queue| source.notify_all_listeners(5, queue));
        assert_eq!(notified, 0);
        assert_eq!(*counter.borrow(), 4); // no increment
    }

    #[test]
    fn test_oneshot_listener_drop_after_notify() {
        let output = Arc::new(AtomicRefCell::new(String::new()));
        let mut source = EventSource::new();

        let handle = {
            // Use a non-Copy type inside the closure to verify FnOnce capture works.
            let prefix = String::from("hello");
            let output_clone = Arc::clone(&output);
            source.add_oneshot_listener(move |suffix: &str, _| {
                *output_clone.borrow_mut() = format!("{prefix} {suffix}");
            })
        };
        assert_eq!(source.len(), 1);

        // First notification triggers and automatically removes the oneshot listener.
        let notified =
            CallbackQueue::queue_and_run(|queue| source.notify_all_listeners("world", queue));
        assert_eq!(notified, 1);
        assert_eq!(source.len(), 0);
        assert_eq!(*output.borrow(), "hello world"); // ' world' appended

        // Second notification does nothing.
        let notified =
            CallbackQueue::queue_and_run(|queue| source.notify_all_listeners("again", queue));
        assert_eq!(notified, 0);
        assert_eq!(*output.borrow(), "hello world");

        // Dropping handle *after* notification should be a safe no-op.
        drop(handle);
        assert_eq!(source.len(), 0);
    }

    #[test]
    fn test_oneshot_listener_drop_before_notify() {
        let is_called = Arc::new(AtomicRefCell::new(false));
        let mut source = EventSource::new();

        let handle = {
            let is_called_clone = Arc::clone(&is_called);
            source.add_oneshot_listener(move |_: (), _| {
                *is_called_clone.borrow_mut() = true;
            })
        };
        assert_eq!(source.len(), 1);

        // Drop handle *before* notifying.
        drop(handle);
        assert_eq!(source.len(), 0);

        let notified = CallbackQueue::queue_and_run(|queue| source.notify_all_listeners((), queue));
        assert_eq!(notified, 0);
        assert!(!*is_called.borrow());
    }

    #[test]
    fn test_mixed_listeners() {
        let log = Arc::new(AtomicRefCell::new(Vec::new()));
        let mut source = EventSource::new();

        let _handle1 = {
            let log_clone = Arc::clone(&log);
            source
                .add_persistent_listener(move |_: (), _| log_clone.borrow_mut().push("persistent"))
        };

        let _handle2 = {
            let log_clone = Arc::clone(&log);
            source.add_oneshot_listener(move |_: (), _| log_clone.borrow_mut().push("oneshot"))
        };

        // First notify_many(2): both run; persistent stays, oneshot is removed.
        let notified = CallbackQueue::queue_and_run(|q| source.notify_many_listeners(2, (), q));
        assert_eq!(notified, 2);
        assert_eq!(source.len(), 1);

        // Second notify_many(2): only the persistent listener remains.
        let notified = CallbackQueue::queue_and_run(|q| source.notify_many_listeners(2, (), q));
        assert_eq!(notified, 1);
        assert_eq!(source.len(), 1);

        assert_eq!(*log.borrow(), vec!["persistent", "oneshot", "persistent"]);
    }

    #[test]
    fn test_drop_source_before_handles() {
        let mut source = EventSource::new();

        let h1 = source.add_persistent_listener(|_: (), _| {});
        let h2 = source.add_oneshot_listener(|_: (), _| {});

        // Drop the source while handles are still alive.
        drop(source);

        // Dropping handles afterward should safely ignore the dead Weak reference.
        drop(h1);
        drop(h2);
    }
}
