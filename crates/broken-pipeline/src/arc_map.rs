//! Maps keyed by operator identity, for pipelines of a few operators.

use std::sync::Arc;

/// The identity of an operator: the address its `Arc` points to.
pub(crate) fn arc_id<T: ?Sized>(value: &Arc<T>) -> usize {
    Arc::as_ptr(value) as *const () as usize
}

/// A map keyed by [`arc_id`], kept as a sorted vector.
///
/// A pipeline is compiled and started once per request and has a handful of operators,
/// so a hash map's setup and hashing would cost more than the lookups it serves.
pub(crate) struct ArcMap<V>(Vec<(usize, V)>);

impl<V> Default for ArcMap<V> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<V> ArcMap<V> {
    fn find(&self, id: usize) -> Result<usize, usize> {
        self.0.binary_search_by_key(&id, |(known, _)| *known)
    }

    pub(crate) fn get(&self, id: usize) -> Option<&V> {
        self.find(id).ok().map(|at| &self.0[at].1)
    }

    pub(crate) fn get_mut(&mut self, id: usize) -> Option<&mut V> {
        self.find(id).ok().map(|at| &mut self.0[at].1)
    }

    /// Sets the value of `id` and returns the one it replaces.
    pub(crate) fn insert(&mut self, id: usize, value: V) -> Option<V> {
        match self.find(id) {
            Ok(at) => Some(std::mem::replace(&mut self.0[at].1, value)),
            Err(at) => {
                self.0.insert(at, (id, value));
                None
            }
        }
    }

    pub(crate) fn get_or_insert_with(&mut self, id: usize, value: impl FnOnce() -> V) -> &mut V {
        let at = self.find(id).unwrap_or_else(|at| {
            self.0.insert(at, (id, value()));
            at
        });
        &mut self.0[at].1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_one_value_per_id_in_any_insertion_order() {
        let mut map = ArcMap::default();
        for id in [30, 10, 20] {
            assert_eq!(map.insert(id, id * 2), None);
        }
        assert_eq!(map.insert(10, 7), Some(20));
        assert_eq!(*map.get_or_insert_with(20, || unreachable!()), 40);
        *map.get_or_insert_with(5, || 1) += 1;
        *map.get_mut(30).unwrap() += 1;
        assert!(map.get_mut(40).is_none());
        assert_eq!(
            [5, 10, 20, 30, 40].map(|id| map.get(id).copied()),
            [Some(2), Some(7), Some(40), Some(61), None]
        );
    }
}
