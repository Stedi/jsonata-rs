//! Immutable data bindings have their own storage so resetting the evaluation
//! arena doesn't invalidate them. Replacing a binding drops its whole arena.

use std::marker::PhantomPinned;
use std::pin::Pin;
use std::ptr::NonNull;

use super::{BoundValue, Bump, Result, Value};

struct Storage {
    arena: Bump,
    _pinned: PhantomPinned,
}

/// A data-only tree. Its nodes may refer to their own allocator, so pin the
/// storage even as the context moves or its list of bindings grows.
pub(super) struct StoredValue {
    _storage: Pin<Box<Storage>>,
    root: NonNull<()>,
}

// SAFETY: This owns the entire tree and its Send arena. Neither constructor
// retains an external reference, a function, or a frame. The tree can only
// be borrowed through &self and StoredValue is not Sync.
unsafe impl Send for StoredValue {}

impl StoredValue {
    fn storage() -> Pin<Box<Storage>> {
        Box::pin(Storage {
            arena: Bump::new(),
            _pinned: PhantomPinned,
        })
    }

    pub(super) fn from_json(json: &str) -> Result<Self> {
        let storage = Self::storage();
        let root = NonNull::from(Value::from_json_str(&storage.arena, json)?).cast();
        Ok(Self {
            _storage: storage,
            root,
        })
    }

    pub(super) fn new(value: &BoundValue) -> Self {
        let storage = Self::storage();
        let root = NonNull::from(value.to_value(&storage.arena)).cast();
        Self {
            _storage: storage,
            root,
        }
    }

    pub(super) fn get<'a>(&'a self) -> &'a Value<'a> {
        // SAFETY: Both constructors store a Value allocated in the pinned
        // arena or a static constant. The arena is never reset. Only immutable
        // data is stored, and every nested reference outlives this borrow.
        unsafe { self.root.cast::<Value<'a>>().as_ref() }
    }
}
