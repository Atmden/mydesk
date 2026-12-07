//! Persistent mapping between device signing keys and IDs.

use std::path::Path;

use anyhow::Result;
use rand::Rng;
use redb::{Database, ReadableTable, TableDefinition};

const KEY_TO_ID: TableDefinition<&[u8], &str> = TableDefinition::new("key_to_id");
const ID_TO_KEY: TableDefinition<&str, &[u8]> = TableDefinition::new("id_to_key");

pub struct IdStore {
    db: Database,
}

impl IdStore {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Database::create(path)?;
        let tx = db.begin_write()?;
        tx.open_table(KEY_TO_ID)?;
        tx.open_table(ID_TO_KEY)?;
        tx.commit()?;
        Ok(Self { db })
    }

    /// Returns the ID bound to `key`, allocating a new random 9-digit ID if needed.
    pub fn id_for_key(&self, key: &[u8; 32]) -> Result<String> {
        {
            let tx = self.db.begin_read()?;
            let t = tx.open_table(KEY_TO_ID)?;
            if let Some(id) = t.get(key.as_slice())? {
                return Ok(id.value().to_string());
            }
        }
        let tx = self.db.begin_write()?;
        let id = {
            let mut k2i = tx.open_table(KEY_TO_ID)?;
            let mut i2k = tx.open_table(ID_TO_KEY)?;
            let existing = k2i.get(key.as_slice())?.map(|v| v.value().to_string());
            if let Some(id) = existing {
                id
            } else {
                let mut rng = rand::thread_rng();
                let id = loop {
                    let candidate = rng.gen_range(100_000_000u32..1_000_000_000).to_string();
                    if i2k.get(candidate.as_str())?.is_none() {
                        break candidate;
                    }
                };
                k2i.insert(key.as_slice(), id.as_str())?;
                i2k.insert(id.as_str(), key.as_slice())?;
                id
            }
        };
        tx.commit()?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ids.redb");
        let a = {
            let store = IdStore::open(&path).unwrap();
            let a = store.id_for_key(&[1; 32]).unwrap();
            let b = store.id_for_key(&[2; 32]).unwrap();
            assert_ne!(a, b);
            assert_eq!(a.len(), 9);
            assert_eq!(store.id_for_key(&[1; 32]).unwrap(), a);
            a
        };
        let store = IdStore::open(&path).unwrap();
        assert_eq!(store.id_for_key(&[1; 32]).unwrap(), a);
    }
}
