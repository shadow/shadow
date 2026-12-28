use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Weak};

use atomic_refcell::AtomicRefCell;
use shadow_shim_helper_rs::syscall_types::ManagedPhysicalMemoryAddr;

use crate::utility::ObjectCounter;
use crate::utility::callback_queue::{CallbackQueue, EventSource, Handle};

/// A type alias for our futex map to reduce type complexity.
type FutexMap = HashMap<ManagedPhysicalMemoryAddr, Futex>;

/// A map of [`ManagedPhysicalMemoryAddr`] to [`Futex`].
///
/// Any [`Futex`] objects added to this table will be auto-removed when all
/// futex clones and [`FutexListenHandles`](FutexListenHandle) are dropped.
pub struct FutexTable {
    /// All futexes that we are tracking. Each futex has a unique physical
    /// address associated with it when it is stored in our table.
    // An `Arc<AtomicRefCell<>>` is used so futexes can remove themselves from
    // the map on drop.
    futexes: Arc<AtomicRefCell<FutexMap>>,
    _counter: ObjectCounter,
}

impl FutexTable {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            futexes: Arc::new(AtomicRefCell::new(HashMap::new())),
            _counter: ObjectCounter::new("FutexTable"),
        }
    }

    /// Add the futex to the table. If the futex already exists in the table,
    /// `futex` will be returned in the `Err` value.
    pub fn add(&mut self, futex: Futex) -> Result<(), Futex> {
        let addr = futex.physical_addr();

        match self.futexes.borrow_mut().entry(addr) {
            Entry::Occupied(_) => Err(futex),
            Entry::Vacant(x) => {
                futex
                    .inner
                    .borrow_mut()
                    .owners
                    .push(Arc::downgrade(&self.futexes));
                x.insert(futex);
                Ok(())
            }
        }
    }

    /// Return a cloned copy of the futex added with `addr`, or None if the
    /// table no longer stores a futex for `addr`.
    pub fn get_cloned(&self, addr: ManagedPhysicalMemoryAddr) -> Option<Futex> {
        self.futexes.borrow().get(&addr).cloned()
    }
}

impl Drop for FutexTable {
    fn drop(&mut self) {
        // Move the map out and release borrow_mut() before dropping any Futex
        // values to avoid a double borrow in the futex drop impl.
        let drained = std::mem::take(&mut *self.futexes.borrow_mut());
        drop(drained);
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
    owners: Vec<Weak<AtomicRefCell<FutexMap>>>,
    _counter: ObjectCounter,
}

/// Handle returned by [`Futex::add_oneshot_listener`].
///
/// Dropping this handle cancels the listener if it has not yet been notified.
/// It also holds a strong [`Futex`] reference so the futex remains in its
/// owning [`FutexTables`](FutexTable) while any listener handle is still alive.
#[derive(Debug)]
pub struct FutexListenHandle {
    // Field order matters: Rust drops `_handle` before `_futex`.
    // 1. Dropping `_handle` unregisters the listener from `EventSource`.
    // 2. Dropping `_futex` may remove it from owning tables.
    _handle: Handle<()>,
    _futex: Futex,
}

impl Futex {
    /// Create a new managed wait queue for the given memory address.
    pub fn new(addr: ManagedPhysicalMemoryAddr) -> Self {
        Self {
            inner: Arc::new(AtomicRefCell::new(Inner {
                addr,
                source: EventSource::new(),
                owners: Vec::new(),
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
        let handle = self
            .inner
            .borrow_mut()
            .source
            .add_oneshot_listener(|(), cbq| notify_fn(cbq));

        FutexListenHandle {
            _handle: handle,
            _futex: self.clone(),
        }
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
    #[cfg(test)]
    fn listener_count(&self) -> usize {
        self.inner.borrow().source.len()
    }
}

impl Drop for Futex {
    fn drop(&mut self) {
        // Don't hold the borrow while removing from owner maps.
        let owners_to_clean = {
            let mut inner = self.inner.borrow_mut();
            inner.owners.retain(|weak| weak.strong_count() > 0);

            // `self` is currently dropping (counted in strong_count), plus 1
            // ref per live table. When strong_count == owners.len() + 1, no
            // external Futex or FutexListenHandle remains.
            if !inner.owners.is_empty() && Arc::strong_count(&self.inner) == inner.owners.len() + 1
            {
                Some(std::mem::take(&mut inner.owners))
            } else {
                None
            }
        };

        // Auto-remove from any owner tables that are still alive.
        if let Some(owners) = owners_to_clean {
            let addr = self.physical_addr();
            for weak in owners {
                if let Some(map) = weak.upgrade() {
                    map.borrow_mut().remove(&addr);
                }
            }
        }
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
        assert!(table.add(futex.clone()).is_err());

        assert!(table.get_cloned(addr(0x1000)).is_some());
        assert!(table.get_cloned(addr(0x2000)).is_none());

        // Dropping the last ref autoremoves it from the table.
        drop(futex);
        assert!(table.get_cloned(addr(0x1000)).is_none());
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

    fn setup(addr: ManagedPhysicalMemoryAddr) -> (FutexTable, Futex, FutexListenHandle) {
        let mut table = FutexTable::new();
        let futex = Futex::new(addr);
        table.add(futex.clone()).unwrap();
        let handle = futex.add_oneshot_listener(|_| {});
        (table, futex, handle)
    }

    #[test]
    fn drop_handle_futex_table() {
        let (table, futex, handle) = setup(addr(0x1000));
        drop(handle);
        drop(futex);
        drop(table);
    }

    #[test]
    fn drop_futex_handle_table() {
        let (table, futex, handle) = setup(addr(0x1000));
        drop(futex);
        drop(handle);
        drop(table);
    }

    #[test]
    fn drop_table_futex_handle() {
        let (table, futex, handle) = setup(addr(0x1000));
        drop(table);
        drop(futex);
        drop(handle);
    }

    #[test]
    fn drop_table_handle_futex() {
        let (table, futex, handle) = setup(addr(0x1000));
        drop(table);
        drop(handle);
        drop(futex);
    }

    #[test]
    fn drop_futex_table_handle() {
        let (table, futex, handle) = setup(addr(0x1000));
        drop(futex);
        drop(table);
        drop(handle);
    }

    #[test]
    fn drop_handle_table_futex() {
        let (table, futex, handle) = setup(addr(0x1000));
        drop(handle);
        drop(table);
        drop(futex);
    }

    #[test]
    fn drop_futex_handle_autoremove() {
        let addr = addr(0x1000);
        let (table, futex, handle) = setup(addr);

        // Dropping futex keeps it in the table because handle is still alive.
        drop(futex);
        assert!(table.get_cloned(addr).is_some());

        // Dropping the last listener handle removes the futex from the table.
        drop(handle);
        assert!(table.get_cloned(addr).is_none());
    }

    #[test]
    fn drop_handle_futex_autoremove() {
        let addr = addr(0x1000);
        let (table, futex, handle) = setup(addr);

        // Dropping handle keeps it in the table because futex is still alive.
        drop(handle);
        assert!(table.get_cloned(addr).is_some());

        // Dropping the last futex removes it from the table.
        drop(futex);
        assert!(table.get_cloned(addr).is_none());
    }
}
