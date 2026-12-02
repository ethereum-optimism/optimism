//! Serves the `interop` namespace a node following a cross-chain verification authority serves
//! the authority: the node's epoch.

mod server;
pub use server::InteropNodeRpc;

#[cfg(test)]
mod tests;
