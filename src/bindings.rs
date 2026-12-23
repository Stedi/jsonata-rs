//! Immutable data bindings have their own storage so resetting the evaluation
//! arena doesn't invalidate them. Replacing a binding drops its whole arena.

use std::ptr::NonNull;

use super::{BoundValue, Bump, Result, Value};

#[cfg(not(test))]
type Storage = Bump;

#[cfg(test)]
struct Storage {
    arena: Bump,
    _guard: tests::DropGuard,
}

#[cfg(test)]
impl Default for Storage {
    fn default() -> Self {
        Self {
            arena: Bump::new(),
            _guard: tests::DropGuard::new(),
        }
    }
}

#[cfg(test)]
impl std::ops::Deref for Storage {
    type Target = Bump;

    fn deref(&self) -> &Bump {
        &self.arena
    }
}

/// A data-only tree. Its nodes may refer to their own allocator, so keep the
/// allocator behind a raw pointer rather than a `Box` whose move would retag
/// live references into it.
pub(super) struct StoredValue {
    storage: NonNull<Storage>,
    root: NonNull<()>,
}

// SAFETY: This owns the entire tree and its Send arena. Neither constructor
// retains an external reference, a function, or a frame. The tree can only
// be borrowed through &self and StoredValue is not Sync.
unsafe impl Send for StoredValue {}

impl StoredValue {
    fn alloc_storage() -> NonNull<Storage> {
        let raw = Box::into_raw(Box::new(Storage::default()));
        // SAFETY: `Box::into_raw` never returns a null pointer.
        unsafe { NonNull::new_unchecked(raw) }
    }

    pub(super) fn from_json(json: &str) -> Result<Self> {
        let storage = Self::alloc_storage();
        // SAFETY: `storage` points to a valid, exclusively owned `Bump` that
        // is neither moved nor freed while `arena` is borrowed.
        let arena: &Bump = unsafe { storage.as_ref() };
        let value = match Value::from_json_str(arena, json) {
            Ok(value) => value,
            Err(err) => {
                // SAFETY: `storage` was allocated via `Box::into_raw` in
                // `alloc_storage`, and no references into it remain after
                // `Value::from_json_str` returned `Err`.
                drop(unsafe { Box::from_raw(storage.as_ptr()) });
                return Err(err);
            }
        };
        let root = NonNull::from(value).cast();
        Ok(Self { storage, root })
    }

    pub(super) fn new(value: &BoundValue) -> Self {
        debug_assert!(!value.contains_range());
        let storage = Self::alloc_storage();
        // SAFETY: `storage` points to a valid, exclusively owned `Bump` that
        // is neither moved nor freed while `arena` is borrowed.
        let arena: &Bump = unsafe { storage.as_ref() };
        let root = NonNull::from(value.to_value(arena)).cast();
        Self { storage, root }
    }

    pub(super) fn get<'a>(&'a self) -> &'a Value<'a> {
        // SAFETY: Both constructors store a Value allocated in `self.storage`
        // or a static constant. The arena is never reset or moved while `self`
        // is alive. Only immutable data is stored, and every nested reference
        // outlives this borrow.
        unsafe { self.root.cast::<Value<'a>>().as_ref() }
    }
}

impl Drop for StoredValue {
    fn drop(&mut self) {
        // SAFETY: `self.storage` was allocated via `Box::into_raw` in
        // `alloc_storage`. `StoredValue` owns it exclusively, and all borrows
        // returned by `get` have ended before `drop` runs.
        drop(unsafe { Box::from_raw(self.storage.as_ptr()) });
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::StoredValue;
    use crate::{BoundValue, Error, Result};

    thread_local! {
        static LIVE_COUNTER: RefCell<Option<Arc<AtomicUsize>>> = const { RefCell::new(None) };
    }

    pub(super) struct DropGuard(Option<Arc<AtomicUsize>>);

    impl DropGuard {
        pub(super) fn new() -> Self {
            let counter = LIVE_COUNTER.with(|slot| slot.borrow().clone());
            if let Some(ref counter) = counter {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            Self(counter)
        }
    }

    impl Drop for DropGuard {
        fn drop(&mut self) {
            if let Some(ref counter) = self.0 {
                counter.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }

    struct CounterScope(Arc<AtomicUsize>);

    impl CounterScope {
        fn enter() -> Self {
            let counter = Arc::new(AtomicUsize::new(0));
            LIVE_COUNTER.with(|slot| {
                *slot.borrow_mut() = Some(Arc::clone(&counter));
            });
            Self(counter)
        }

        fn live(&self) -> usize {
            self.0.load(Ordering::Relaxed)
        }
    }

    impl Drop for CounterScope {
        fn drop(&mut self) {
            LIVE_COUNTER.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    #[test]
    fn drop_and_error_paths_release_backing_storage() -> Result<()> {
        let scope = CounterScope::enter();
        assert_eq!(scope.live(), 0);

        let from_json = StoredValue::from_json(r#"{"a":[1,2]}"#)?;
        assert_eq!(scope.live(), 1);
        assert_eq!(from_json.get().serialize(false), r#"{"a":[1,2]}"#);
        drop(from_json);
        assert_eq!(scope.live(), 0);

        assert!(matches!(
            StoredValue::from_json("{invalid"),
            Err(Error::InvalidJson(_))
        ));
        assert_eq!(scope.live(), 0);

        let from_bound = StoredValue::new(&BoundValue::Number(42.0));
        assert_eq!(scope.live(), 1);
        assert_eq!(from_bound.get().serialize(false), "42");
        drop(from_bound);
        assert_eq!(scope.live(), 0);
        Ok(())
    }
}
