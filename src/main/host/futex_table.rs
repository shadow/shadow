use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use atomic_refcell::AtomicRefCell;
use shadow_shim_helper_rs::syscall_types::ManagedPhysicalMemoryAddr;

use crate::utility::ObjectCounter;
use crate::utility::callback_queue::{CallbackQueue, EventSource, Handle};

/// A map of [`ManagedPhysicalMemoryAddr`] to [`Futex`].
pub struct FutexTable {
    /// All futexes that we are tracking. Each futex has a unique physical address associated with
    /// it when it is stored in our table, which we refer to as a table index or table indices.
    futexes: HashMap<ManagedPhysicalMemoryAddr, Futex>,
    _counter: ObjectCounter,
}

impl FutexTable {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            futexes: HashMap::new(),
            _counter: ObjectCounter::new("FutexTable"),
        }
    }

    /// Add the futex to the table. If the futex already exists in the table, `futex` will be
    /// returned in the `Err` value.
    pub fn add(&mut self, futex: Futex) -> Result<(), Futex> {
        let addr = futex.physical_addr();

        match self.futexes.entry(addr) {
            Entry::Occupied(_) => Err(futex),
            Entry::Vacant(x) => {
                x.insert(futex);
                Ok(())
            }
        }
    }

    pub fn remove(&mut self, addr: ManagedPhysicalMemoryAddr) -> Option<Futex> {
        self.futexes.remove(&addr)
    }

    pub fn get(&self, addr: ManagedPhysicalMemoryAddr) -> Option<&Futex> {
        self.futexes.get(&addr)
    }
}

/// A futex (Fast Userspace Mutex) is a managed wait queue attached to a memory
/// address. Threads can add listeners to a futex (supporting `futex_wait`), and
/// different threads can wake a number of waiting listeners (supporting
/// `futex_wake`).
#[derive(Debug, Clone)]
pub struct Futex {
    inner: Arc<AtomicRefCell<Inner>>,
}

#[derive(Debug)]
struct Inner {
    addr: ManagedPhysicalMemoryAddr,
    source: EventSource<()>,
    _counter: ObjectCounter,
}

pub type FutexListenHandle = Handle<()>;

impl Futex {
    /// Create a new managed wait queue for the given memory address.
    pub fn new(addr: ManagedPhysicalMemoryAddr) -> Self {
        Self {
            inner: Arc::new(AtomicRefCell::new(Inner {
                addr,
                source: EventSource::new(),
                _counter: ObjectCounter::new("Futex"),
            })),
        }
    }

    fn physical_addr(&self) -> ManagedPhysicalMemoryAddr {
        self.inner.borrow().addr
    }

    /// Supports `futex_wait()`: add a listener that will invoke the given
    /// `notify_fn` when it is activated by a call to
    /// [`Self::notify_many_listeners`].
    ///
    /// The listener will be notified at most once. It is removed (cancelled)
    /// once it is notified, or when the returned handle is dropped.
    pub fn add_oneshot_listener(
        &self,
        notify_fn: impl FnOnce(&mut CallbackQueue) + Send + Sync + 'static,
    ) -> FutexListenHandle {
        self.inner
            .borrow_mut()
            .source
            .add_oneshot_listener(|(), cbq| notify_fn(cbq))
    }

    /// Supports `futex_wake()`: activate the given `count` of listeners
    /// previously added with [`Self::add_oneshot_listener`] by invoking
    /// their `notify_fn` callbacks.
    ///
    /// Returns the number of listeners notified.
    pub fn notify_many_listeners(&self, count: usize) -> usize {
        CallbackQueue::queue_and_run_with_legacy(|cbq| {
            self.inner
                .borrow_mut()
                .source
                .notify_many_listeners(count, (), cbq)
        })
    }

    /// Returns the current number of active listener handles whose `notify_fn`
    /// callback functions have not yet been invoked.
    pub fn listener_count(&self) -> usize {
        self.inner.borrow().source.len()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn addr(val: usize) -> ManagedPhysicalMemoryAddr {
        ManagedPhysicalMemoryAddr::from(val)
    }

    #[test]
    fn table_add_get_remove() {
        let mut table = FutexTable::new();
        let futex = Futex::new(addr(0x1000));

        assert!(table.add(futex.clone()).is_ok());
        // Adding a duplicate address should fail and return the futex.
        assert!(table.add(futex).is_err());

        assert!(table.get(addr(0x1000)).is_some());
        assert!(table.get(addr(0x2000)).is_none());

        assert!(table.remove(addr(0x1000)).is_some());
        assert!(table.get(addr(0x1000)).is_none());
    }

    #[test]
    fn futex_notify_listeners_and_count() {
        let futex = Futex::new(addr(0x1000));
        let notified = Arc::new(AtomicUsize::new(0));

        assert_eq!(futex.listener_count(), 0);

        let _handles: Vec<_> = (0..3)
            .map(|_| {
                let notified = Arc::clone(&notified);
                futex.add_oneshot_listener(move |_| {
                    notified.fetch_add(1, Ordering::Relaxed);
                })
            })
            .collect();

        assert_eq!(futex.listener_count(), 3);

        // Notify 2 of the 3 listeners.
        assert_eq!(futex.notify_many_listeners(2), 2);
        assert_eq!(notified.load(Ordering::Relaxed), 2);
        assert_eq!(futex.listener_count(), 1);

        // Notifying more than remain only wakes the last 1, and never re-wakes
        // prior ones.
        assert_eq!(futex.notify_many_listeners(5), 1);
        assert_eq!(notified.load(Ordering::Relaxed), 3);
        assert_eq!(futex.listener_count(), 0);
    }

    #[test]
    fn dropping_handle_cancels_listener() {
        let futex = Futex::new(addr(0x1000));
        let notified = Arc::new(AtomicUsize::new(0));

        let n = Arc::clone(&notified);
        let handle = futex.add_oneshot_listener(move |_| {
            n.fetch_add(1, Ordering::Relaxed);
        });

        assert_eq!(futex.listener_count(), 1);

        drop(handle);
        assert_eq!(futex.listener_count(), 0);
        assert_eq!(futex.notify_many_listeners(1), 0);
        assert_eq!(notified.load(Ordering::Relaxed), 0);
    }
}
