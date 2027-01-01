//! Disposable process-local index of verified visible text. Never an authority.
use super::*;
use std::collections::VecDeque;
use std::sync::Mutex;

const MAX_ENTRIES: usize = 512;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const FILTER_WORDS: usize = 64;

#[derive(PartialEq, Eq)]
pub(super) struct Key {
    pub(super) workspace: Uuid,
    pub(super) session: Uuid,
    pub(super) event: Uuid,
    pub(super) digest: String,
}

pub(super) struct VisibleText {
    pub(super) text: Box<str>,
    pub(super) folded: Box<str>,
    pub(super) sha256: String,
    pub(super) assets: Box<[AssetRef]>,
    // Byte trigrams preserve literal UTF-8 matching. Collisions only cause an
    // extra scan; the filter never produces a hit or changes byte offsets.
    filter: [u64; FILTER_WORDS],
}

fn bit(gram: &[u8]) -> usize {
    let value = (u32::from(gram[0].to_ascii_lowercase()) << 16)
        | (u32::from(gram[1].to_ascii_lowercase()) << 8)
        | u32::from(gram[2].to_ascii_lowercase());
    (value.wrapping_mul(0x9e37_79b1) >> 20) as usize
}

impl VisibleText {
    pub(super) fn build(
        text: String,
        assets: Vec<AssetRef>,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Self, RpcError> {
        check()?;
        let folded = text.to_ascii_lowercase().into_boxed_str();
        let sha256 = format!("{:x}", Sha256::digest(text.as_bytes()));
        let mut filter = [0; FILTER_WORDS];
        for (offset, gram) in folded.as_bytes().windows(3).enumerate() {
            if offset % (64 * 1024) == 0 {
                check()?;
            }
            let bit = bit(gram);
            filter[bit / 64] |= 1 << (bit % 64);
        }
        check()?;
        Ok(Self {
            text: text.into_boxed_str(),
            folded,
            sha256,
            assets: assets.into_boxed_slice(),
            filter,
        })
    }

    pub(super) fn may_contain(&self, query: &str) -> bool {
        query.as_bytes().windows(3).all(|gram| {
            let bit = bit(gram);
            self.filter[bit / 64] & (1 << (bit % 64)) != 0
        })
    }

    fn charge(&self, key: &Key) -> usize {
        std::mem::size_of::<Entry>()
            + std::mem::size_of::<Self>()
            + 2 * std::mem::size_of::<usize>() // Arc counters
            + key.digest.capacity()
            + self.text.len()
            + self.folded.len()
            + self.sha256.capacity()
            + std::mem::size_of_val(&*self.assets)
            + self.assets.iter().map(|a| a.sha256.capacity()).sum::<usize>()
    }
}

struct Entry {
    key: Key,
    value: Arc<VisibleText>,
    charge: usize,
}
#[derive(Default)]
struct Entries {
    verified: Option<journal::TranscriptFileVersion>,
    rows: VecDeque<Entry>,
    bytes: usize,
}
impl Entries {
    fn retain(&mut self, keep: impl Fn(&Key) -> bool) {
        self.rows.retain(|entry| keep(&entry.key));
        self.bytes = self.rows.iter().map(|entry| entry.charge).sum();
    }
}

#[derive(Default)]
pub(super) struct HistoryIndex(Mutex<Entries>);
impl HistoryIndex {
    pub(super) fn verified(&self, file: &journal::TranscriptFileVersion) -> bool {
        // Linux filesystems can give consecutive writes the same timestamp.
        // Waiting out the tick alone cannot validate a previously cached row.
        !cfg!(target_os = "linux")
            || self
                .0
                .lock()
                .is_ok_and(|e| e.verified.as_ref() == Some(file))
    }

    pub(super) fn remember_verified(&self, file: &journal::TranscriptFileVersion) {
        if let Ok(mut entries) = self.0.lock() {
            entries.verified = Some(file.clone());
        }
    }

    pub(super) fn get(&self, key: &Key) -> Option<Arc<VisibleText>> {
        // A cache fault is a miss, never permission to skip canonical reads.
        let mut entries = self.0.lock().ok()?;
        let position = entries.rows.iter().position(|entry| &entry.key == key)?;
        let entry = entries.rows.remove(position)?;
        let value = entry.value.clone();
        entries.rows.push_back(entry);
        Some(value)
    }

    pub(super) fn insert(&self, key: Key, value: Arc<VisibleText>) {
        let charge = value.charge(&key);
        if charge > MAX_BYTES {
            return;
        }
        let Ok(mut entries) = self.0.lock() else {
            return;
        };
        entries.retain(|old| {
            (old.workspace, old.session, old.event) != (key.workspace, key.session, key.event)
        });
        while entries.rows.len() >= MAX_ENTRIES || entries.bytes + charge > MAX_BYTES {
            let Some(old) = entries.rows.pop_front() else {
                return;
            };
            entries.bytes -= old.charge;
        }
        entries.bytes += charge;
        entries.rows.push_back(Entry { key, value, charge });
    }

    pub(super) fn remove_session(&self, workspace: Uuid, session: Uuid) {
        if let Ok(mut entries) = self.0.lock() {
            entries.retain(|key| (key.workspace, key.session) != (workspace, session));
        }
    }

    pub(super) fn remove_workspace(&self, workspace: Uuid) {
        if let Ok(mut entries) = self.0.lock() {
            entries.retain(|key| key.workspace != workspace);
        }
    }

    pub(super) fn clear(&self) {
        // Recovery discards even a poisoned derived index. No durable record,
        // authorization, journal head or asset ownership is reconstructed here.
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = Entries::default();
        self.0.clear_poison();
    }
}

#[cfg(test)]
#[path = "../../tests/unit/storage/history_index.rs"]
mod tests;
