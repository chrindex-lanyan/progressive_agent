//! Registry of logical clients admitted by the core.
//!
//! A logical client is one user-facing session, grouped by the trusted ingress
//! plugin instance that transmits it. The registry only maps that association
//! to a core-generated client reference; authentication, physical HTTP/WS
//! connections and their grouping stay inside the plugin.
//!
//! The key is a correlation label chosen by the plugin, not a password, token
//! or device identity. The registry never logs or echoes it in an error and
//! compares it byte for byte. Re-opening the same (instance, key) pair is
//! idempotent: it returns the existing reference and does not consume another
//! slot, even when the shared capacity is already used up.
//!
//! The capacity is shared by every plugin instance and is not an RPC
//! concurrency limit. The registry is plain synchronous state; the core owns it
//! behind its own outer lock.

use std::collections::HashMap;
use std::fmt;

use serde_json::json;
use uuid::Uuid;

use crate::wire::{CAPACITY_FULL, CLIENT_CLOSED, RpcError};

/// Maximum accepted length of a client key, in bytes.
pub const MAX_KEY_BYTES: usize = 256;

/// Clients registered by one plugin instance.
#[derive(Debug, Default)]
struct InstanceClients {
    /// Plugin-chosen key to the reference that was handed out for it.
    by_key: HashMap<String, Uuid>,
    /// Client reference to the key that produced it.
    by_ref: HashMap<Uuid, String>,
}

/// Bounded registry of logical clients shared by every ingress plugin.
pub struct ClientRegistry {
    limit: usize,
    total: usize,
    instances: HashMap<Uuid, InstanceClients>,
}

impl ClientRegistry {
    /// Creates a registry with a fixed capacity of at least one client.
    ///
    /// The capacity is a process-start setting; zero is neither "unlimited"
    /// nor "disable every client", so it is rejected instead of silently
    /// changing the configured meaning.
    pub fn new(limit: usize) -> Self {
        assert!(limit > 0, "client capacity must be at least 1");
        Self {
            limit,
            total: 0,
            instances: HashMap::new(),
        }
    }

    /// Registers one logical client and returns its reference.
    ///
    /// Repeating the same instance/key pair returns the reference that was
    /// already issued. A genuinely new client is rejected with CAPACITY_FULL
    /// once the shared capacity is used up, leaving existing clients intact.
    /// Invalid keys are rejected with invalid_params without echoing them.
    pub fn open(&mut self, plugin_instance: Uuid, key: &str) -> Result<Uuid, RpcError> {
        validate_key(key)?;
        if let Some(clients) = self.instances.get(&plugin_instance)
            && let Some(existing) = clients.by_key.get(key)
        {
            return Ok(*existing);
        }
        if self.total >= self.limit {
            return Err(RpcError::new(CAPACITY_FULL, "client capacity is full")
                .with_data(json!({"limit": self.limit, "active": self.total})));
        }

        let client_ref = Uuid::new_v4();
        let clients = self.instances.entry(plugin_instance).or_default();
        clients.by_key.insert(key.to_owned(), client_ref);
        clients.by_ref.insert(client_ref, key.to_owned());
        self.total += 1;
        Ok(client_ref)
    }

    /// Releases a client reference owned by the given plugin instance.
    ///
    /// An unknown reference returns Ok(false). A reference that exists but
    /// belongs to another plugin instance is reported as CLIENT_CLOSED and is
    /// deliberately left registered for its real owner.
    pub fn close(&mut self, plugin_instance: Uuid, client_ref: Uuid) -> Result<bool, RpcError> {
        let Some(owner) = self.owner_of(client_ref) else {
            return Ok(false);
        };
        if owner != plugin_instance {
            return Err(RpcError::new(
                CLIENT_CLOSED,
                "client reference belongs to another plugin instance",
            ));
        }
        let Some(clients) = self.instances.get_mut(&owner) else {
            return Ok(false);
        };
        let Some(key) = clients.by_ref.remove(&client_ref) else {
            return Ok(false);
        };
        clients.by_key.remove(&key);
        if clients.by_ref.is_empty() {
            self.instances.remove(&owner);
        }
        self.total = self.total.saturating_sub(1);
        Ok(true)
    }

    /// Reports whether the reference is registered to the given instance.
    pub fn contains(&self, plugin_instance: Uuid, client_ref: Uuid) -> bool {
        self.instances
            .get(&plugin_instance)
            .is_some_and(|clients| clients.by_ref.contains_key(&client_ref))
    }

    /// Forgets every client registered by a plugin instance.
    ///
    /// Returns the number of released slots. Used when the plugin exits, times
    /// out or is restarted; clients of every other instance are untouched.
    pub fn clear_instance(&mut self, plugin_instance: Uuid) -> usize {
        let Some(clients) = self.instances.remove(&plugin_instance) else {
            return 0;
        };
        let released = clients.by_ref.len();
        self.total = self.total.saturating_sub(released);
        released
    }

    /// References used for event routing; these are not authentication credentials.
    pub fn references(&self, plugin_instance: Uuid) -> Vec<Uuid> {
        self.instances
            .get(&plugin_instance)
            .map(|clients| clients.by_ref.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Number of registered clients across every plugin instance.
    pub fn len(&self) -> usize {
        self.total
    }

    /// Returns true when no logical client is registered.
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// Fixed capacity shared by every plugin instance.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Instance that currently owns a client reference, if any.
    pub(crate) fn owner_of(&self, client_ref: Uuid) -> Option<Uuid> {
        self.instances
            .iter()
            .find(|(_, clients)| clients.by_ref.contains_key(&client_ref))
            .map(|(instance, _)| *instance)
    }
}

impl fmt::Debug for ClientRegistry {
    /// Reports occupancy only; plugin-chosen keys are never rendered.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClientRegistry")
            .field("limit", &self.limit)
            .field("len", &self.total)
            .field("instances", &self.instances.len())
            .finish()
    }
}

/// Checks a client key without ever including its value in the error.
fn validate_key(key: &str) -> Result<(), RpcError> {
    if key.trim().is_empty() {
        return Err(RpcError::invalid_params("client key must not be blank"));
    }
    if key.contains('\0') {
        return Err(RpcError::invalid_params("client key must not contain NUL"));
    }
    if key.len() > MAX_KEY_BYTES {
        return Err(RpcError::invalid_params("client key is too long")
            .with_data(json!({"max_key_bytes": MAX_KEY_BYTES})));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/common/clients.rs"]
mod tests;
