use super::{KbScope, KbService, RpcError, conflict};

type KbResult<T> = Result<T, RpcError>;
use serde::{Deserialize, Serialize};

/// Scope-attributed logical estimate; shared SQLite pages and WAL bytes cannot
/// be attributed precisely. This is not a cap on the Core database file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KbStorageUsage {
    /// Attributed bytes of library content (items, evidence, revisions,
    /// relations, proposals, categories, tags and their indexes).
    pub estimated_bytes: i64,
    /// The content quota for this scope.
    pub limit_bytes: i64,
    /// Attributed bytes of the bounded operational ledgers (`kb_audits` and
    /// `kb_ops`). Reported separately because these rows are pruned by count,
    /// keep bounded operation receipts, and never block content admission.
    pub ledger_bytes: i64,
}

impl KbService {
    fn quota_store(
        &self,
        scope: KbScope,
    ) -> KbResult<std::sync::MutexGuard<'_, crate::storage::Storage>> {
        if scope == KbScope::Global
            && let Some(host) = &self.host_global
        {
            return host.store();
        }
        self.store()
    }

    /// Returns the estimate and configured capacity for this library.
    pub fn storage_usage(&self, scope: KbScope) -> KbResult<KbStorageUsage> {
        self.quota_store(scope)?.kb_storage_usage(scope)
    }

    /// Trusted host configuration API (not an agent tool or client RPC).
    /// A lower limit takes effect immediately without invalidating existing rows.
    pub fn set_storage_limit(&self, scope: KbScope, bytes: i64) -> KbResult<()> {
        if bytes <= 0 {
            return Err(conflict(
                scope,
                "storage",
                "kb_storage_quota_invalid",
                "KB storage limit must be positive",
            ));
        }
        self.quota_store(scope)?.kb_set_storage_limit(scope, bytes)
    }
}
