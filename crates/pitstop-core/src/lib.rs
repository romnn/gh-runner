//! The provider-independent core of pitstop: the configuration, the CPU and memory budgets, the
//! scheduling of queued jobs, and the provider abstraction.
//!
//! A provider creates and deletes the VMs that run jobs.
//! Each provider lives in a crate of its own, such as `pitstop-incus`, and depends on this one.
