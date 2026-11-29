//! B39a reference protocol. No paths, POSIX calls, clocks or network.
//! Not a SQL backend or a no_std crate; NativeEntry/serde currently use std.
use sedravasql_native_engine::{
    batch_fingerprint, validate_batch, Error, NativeChange, NativeCommit, NativeEntry,
    NativeMutation, Result,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_COMMITS: usize = 64;
pub const MAX_HISTORY: usize = 1024 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub key: String,
    pub fingerprint: String,
    pub ops: Vec<NativeMutation>,
    pub receipt: NativeCommit,
}
#[derive(Default)]
pub struct State {
    pub rows: BTreeMap<(String, String), NativeEntry>,
    pub history: Vec<Record>,
}
fn bad() -> Error {
    Error::Invalid("B39a: invalid generation")
}
impl State {
    pub fn sequence(&self) -> u64 {
        self.history.len() as u64
    }
    pub fn bytes(&self) -> Result<Vec<u8>> {
        let b = serde_json::to_vec(&self.history).map_err(|_| bad())?;
        if b.len() > MAX_HISTORY {
            return Err(Error::Capacity("B39a reference history budget"));
        }
        Ok(b)
    }
    pub fn decode(b: &[u8]) -> Result<Self> {
        if b.len() > MAX_HISTORY {
            return Err(Error::Capacity("B39a reference history budget"));
        }
        let records: Vec<Record> = serde_json::from_slice(b).map_err(|_| bad())?;
        if records.len() > MAX_COMMITS {
            return Err(bad());
        }
        let mut state = Self::default();
        for r in records {
            let (next, result) = state.prepare(&r.key, &r.ops)?;
            let next = next.ok_or_else(bad)?;
            if result != r.receipt || next.history.last() != Some(&r) {
                return Err(bad());
            }
            state = next;
        }
        if state.bytes()? != b {
            return Err(bad());
        }
        Ok(state)
    }
    pub fn prepare(
        &self,
        key: &str,
        ops: &[NativeMutation],
    ) -> Result<(Option<Self>, NativeCommit)> {
        validate_batch(key, ops)?;
        let fp = batch_fingerprint(ops)?;
        if let Some(record) = self.history.iter().find(|r| r.key == key) {
            if record.fingerprint != fp {
                return Err(Error::Conflict("B39a: changed request".into()));
            }
            let mut receipt = record.receipt.clone();
            receipt.replayed = true;
            return Ok((None, receipt));
        }
        if self.history.len() >= MAX_COMMITS {
            return Err(Error::Capacity("B39a reference transaction budget"));
        }
        let mut entries = Vec::new();
        for op in ops {
            let prev = self.rows.get(&(op.namespace.clone(), op.key.clone()));
            let revision = prev.map_or(0, |r| r.revision);
            if revision != op.expected_revision
                || matches!(op.change, NativeChange::Delete)
                    && prev.is_none_or(|r| r.value.is_none())
            {
                return Err(Error::Conflict(
                    "B39a: revision mismatch or absent delete".into(),
                ));
            }
            entries.push(NativeEntry {
                namespace: op.namespace.clone(),
                key: op.key.clone(),
                revision: revision + 1,
                value: match &op.change {
                    NativeChange::Put(s) => Some(s.clone()),
                    NativeChange::Delete => None,
                },
            });
        }
        let receipt = NativeCommit {
            sequence: self.sequence() + 1,
            entries,
            replayed: false,
        };
        let mut next = Self {
            rows: self.rows.clone(),
            history: self.history.clone(),
        };
        for r in &receipt.entries {
            next.rows
                .insert((r.namespace.clone(), r.key.clone()), r.clone());
        }
        next.history.push(Record {
            key: key.into(),
            fingerprint: fp,
            ops: ops.to_vec(),
            receipt: receipt.clone(),
        });
        next.bytes()?;
        Ok((Some(next), receipt))
    }
}
/// A host-owned, scoped publication capability. No authority from a row ID.
/// publish must compare the expected *monotonic* head, atomically bind rows
/// and receipts, acknowledge only after durability. An I/O error may mean
/// unknown outcome: reopen and retry the original key and operations.
/// Host must enforce its own authority/revocation and serialization.
pub trait Publication {
    fn load(&mut self) -> Result<State>;
    fn publish(&mut self, expected: u64, next: &State) -> Result<()>;
}
pub fn commit(
    host: &mut impl Publication,
    key: &str,
    ops: &[NativeMutation],
) -> Result<NativeCommit> {
    let state = host.load()?;
    let (next, result) = state.prepare(key, ops)?;
    if let Some(next) = next {
        host.publish(state.sequence(), &next)?;
    }
    Ok(result)
}
