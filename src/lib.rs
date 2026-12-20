//! `muninn` — an MCP server fronting a plain-markdown vault for
//! multi-tenant agent memory.
//!
//! See `openspec/changes/build-muninn-mcp-server/` for the full specification.

pub mod backlink;
pub mod channels;
pub mod config;
pub mod error;
pub mod frontmatter;
pub mod mcp;
pub mod migration;
mod notes;
pub mod path;
pub mod policy;
pub mod recall;
pub mod scheme;
pub mod session_context;
pub mod storage;
pub mod telemetry;
pub mod template;
pub mod tools;
pub mod transport;
pub mod wikilink;
pub mod write_locks;

pub use error::{ErrorCode, MuninnError};
pub use mcp::MuninnServer;
#[cfg(feature = "distributed")]
pub mod distributed;
