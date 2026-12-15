//! The key-value store of a browser, where the database holds nothing (see `sqlez`): its keys live
//! in memory, for the life of the page, so that what the page writes it reads back, such as a
//! dismissed notification or a panel's size. Built on every target, so that native tests cover
//! it.

use std::{collections::BTreeMap, sync::Arc};

use parking_lot::RwLock;

/// The unscoped keys (`kv_store`) and those of each namespace (`scoped_kv_store`), apart.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    namespace: Option<String>,
    key: String,
}

/// Shared by the clones of a store: the main thread and the workers read and write the same
/// keys, under a `parking_lot` lock, which the main thread of a browser may wait for.
#[derive(Clone, Default)]
pub struct MemoryKeyValueStore(Arc<RwLock<BTreeMap<Key, String>>>);

impl MemoryKeyValueStore {
    pub fn read(&self, namespace: Option<&str>, key: &str) -> Option<String> {
        self.0
            .read()
            .get(&Key {
                namespace: namespace.map(str::to_string),
                key: key.to_string(),
            })
            .cloned()
    }

    pub fn write(&self, namespace: Option<&str>, key: String, value: String) {
        self.0.write().insert(
            Key {
                namespace: namespace.map(str::to_string),
                key,
            },
            value,
        );
    }

    pub fn delete(&self, namespace: Option<&str>, key: String) {
        self.0.write().remove(&Key {
            namespace: namespace.map(str::to_string),
            key,
        });
    }

    pub fn delete_namespace(&self, namespace: &str) {
        self.0
            .write()
            .retain(|key, _| key.namespace.as_deref() != Some(namespace));
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryKeyValueStore;

    #[test]
    fn keys_are_kept_apart_by_namespace() {
        let store = MemoryKeyValueStore::default();
        assert_eq!(store.read(None, "key-1"), None);

        store.write(None, "key-1".into(), "one".into());
        store.write(Some("a"), "key-1".into(), "a1".into());
        store.write(Some("b"), "key-1".into(), "b1".into());
        assert_eq!(store.read(None, "key-1").as_deref(), Some("one"));
        assert_eq!(store.read(Some("a"), "key-1").as_deref(), Some("a1"));
        assert_eq!(store.read(Some("b"), "key-1").as_deref(), Some("b1"));

        store.write(None, "key-1".into(), "one-2".into());
        assert_eq!(store.read(None, "key-1").as_deref(), Some("one-2"));

        store.delete(Some("a"), "key-1".into());
        assert_eq!(store.read(Some("a"), "key-1"), None);
        assert_eq!(store.read(None, "key-1").as_deref(), Some("one-2"));

        store.write(Some("b"), "key-2".into(), "b2".into());
        store.delete_namespace("b");
        assert_eq!(store.read(Some("b"), "key-1"), None);
        assert_eq!(store.read(Some("b"), "key-2"), None);
        assert_eq!(store.read(None, "key-1").as_deref(), Some("one-2"));
    }

    #[test]
    fn clones_share_their_keys() {
        let store = MemoryKeyValueStore::default();
        let clone = store.clone();
        clone.write(None, "shared".into(), "yes".into());
        assert_eq!(store.read(None, "shared").as_deref(), Some("yes"));
    }
}
