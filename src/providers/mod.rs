//! Provider protocol adapters and bounded stream decoding.
pub(crate) mod anthropic;
pub(crate) mod capabilities;
pub mod catalog;
pub mod chat;
pub(crate) mod continuation;
pub(crate) mod credentials;
pub(crate) mod discovery;
pub(crate) mod images;
pub(crate) mod plugin;
pub mod registry;
pub(crate) mod responses;
pub(crate) mod search;
pub mod sse;
