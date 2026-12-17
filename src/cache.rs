use std::{cell::RefCell, sync::Arc};

// A value built on first use and kept until cleared. The cell is private to this module, so the
// only way to the value is `get`.
pub(crate) struct Cache<T>(RefCell<Option<Arc<T>>>);

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self(RefCell::new(None))
    }
}

impl<T> Cache<T> {
    // The value, and what `build` returned beside it when this call built it. The cell is taken
    // while `build` runs: a build that asks for its own cache panics.
    pub(crate) fn get<R>(&self, build: impl FnOnce() -> (T, R)) -> (Arc<T>, Option<R>) {
        let mut slot = self.0.borrow_mut();
        match &*slot {
            Some(value) => (value.clone(), None),
            None => {
                let (value, reads) = build();
                (slot.insert(Arc::new(value)).clone(), Some(reads))
            }
        }
    }

    pub(crate) fn clear(&self) {
        self.0.take();
    }

    pub(crate) fn building(&self) -> bool {
        self.0.try_borrow_mut().is_err()
    }

    #[cfg(test)]
    pub(crate) fn built(&self) -> bool {
        self.0.borrow().is_some()
    }
}
