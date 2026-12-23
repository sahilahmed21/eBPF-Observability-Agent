//! Kernel-recorded test receipts. See `docs/architecture/merge-receipts.md`.

pub mod audit;
mod btf;
pub mod env;
pub mod gate;
pub mod git;
pub mod lease;
pub mod receipt;
pub mod record;
pub mod remote;
pub mod store;

use sha2::{Digest as _, Sha256};

fn hex(h: Sha256) -> String {
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256(data: &[u8]) -> String {
    hex(Sha256::new_with_prefix(data))
}
