//! agents-runtime (`arun`): a wire, a record, and bodies on demand for swarms of agents. Clients speak MCP to the
//! hub; the runtime speaks ACP to harnesses; Postgres underneath is the implementation.
pub mod acp;
pub mod agui;
pub mod dispatch;
pub mod gateway;
pub mod hub;
pub mod pg;
pub mod lifecycle;
pub mod pool;
pub mod rebuild;
