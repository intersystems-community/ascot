use std::{cell::RefCell, collections::HashSet, sync::Arc};

use crate::{
    DocKind, ERROR_NAMES, IMPLICIT_DEFINITIONS, Name, SQL_NAMES, WorkspaceStruct,
    check::sql::resolve::Index, macro_expand::IncludeSet,
};

// A node of the dependency graph that is no document, and what is built under it.
pub(crate) trait Node {
    const NAME: (DocKind, &'static str);
    type Value;
}

pub(crate) struct SqlNames;
pub(crate) struct ErrorNames;
pub(crate) struct ImplicitDefinitions;

impl Node for SqlNames {
    const NAME: (DocKind, &'static str) = (DocKind::Cls, SQL_NAMES);
    type Value = Index;
}

impl Node for ErrorNames {
    const NAME: (DocKind, &'static str) = (DocKind::Inc, ERROR_NAMES);
    type Value = IncludeSet;
}

impl Node for ImplicitDefinitions {
    const NAME: (DocKind, &'static str) = (DocKind::Inc, IMPLICIT_DEFINITIONS);
    type Value = IncludeSet;
}

// `N`'s value, built on first use and kept until cleared. The cell is private to this module, so
// the only way to the value is `cached`.
pub(crate) struct Cache<N: Node>(RefCell<Option<Arc<N::Value>>>);

impl<N: Node> Default for Cache<N> {
    fn default() -> Self {
        Self(RefCell::new(None))
    }
}

impl<N: Node> Cache<N> {
    pub(crate) fn building(&self) -> bool {
        self.0.try_borrow_mut().is_err()
    }

    #[cfg(test)]
    pub(crate) fn built(&self) -> bool {
        self.0.borrow().is_some()
    }
}

impl WorkspaceStruct {
    // `cache`'s value, built when absent, with what the build read recorded as its node's edges.
    // The cell is taken while `build` runs: a build that asks for its own cache panics.
    pub(crate) fn cached<N: Node>(
        &self,
        cache: &Cache<N>,
        build: impl FnOnce() -> (N::Value, HashSet<Name>),
    ) -> Arc<N::Value> {
        let mut slot = cache.0.borrow_mut();
        match &*slot {
            Some(value) => value.clone(),
            None => {
                let (value, reads) = build();
                self.record_deps(Some((N::NAME.0, N::NAME.1.to_string())), reads);
                slot.insert(Arc::new(value)).clone()
            }
        }
    }

    // Clears the cache whose node `name` is; of a server include, what was fetched.
    pub(crate) fn drop_cache(&self, name: &Name) {
        match (name.0, name.1.as_str()) {
            SqlNames::NAME => drop(self.sql_index.0.take()),
            ErrorNames::NAME => drop(self.error_names.0.take()),
            ImplicitDefinitions::NAME => drop(self.implicit_definitions.0.take()),
            (DocKind::Inc, name) => drop(self.iris_includes.borrow_mut().remove(name)),
            _ => {}
        }
    }
}
