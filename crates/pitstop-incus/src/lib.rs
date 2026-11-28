//! The incus provider of pitstop.
//!
//! It runs every job in a fresh incus VM created from the runner's base image, and deletes the VM
//! when the job ends.
//! It drives incus through the `incus` command line with `--format json`, so it uses the user's
//! incus remotes, projects and permissions.

// The provider abstraction this crate implements lives in `pitstop-core`; the import keeps the
// dependency in use until the first implementation names its items.
use pitstop_core as _;
