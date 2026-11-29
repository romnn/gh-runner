//! Reconciliation: listing this installation's VMs in every recorded location, and deleting
//! those no runner task protects.
//!
//! It is the one way leftovers are deleted: a VM whose runner task ended before deleting it, a
//! VM a cancelled creation published late, and a VM an earlier run left.

use crate::error_chain;
use crate::provider::Claim;
use crate::records::{LocationRecord, VmRecord};
use crate::runner::{self, Context};

/// This installation's VMs as a pass found them in one location.
struct Found {
    location: LocationRecord,
    /// The VMs' names, or `None` when the location could not be listed.
    vms: Option<Vec<String>>,
}

/// This installation's VMs as a pass found them in every recorded location.
pub(crate) struct Inventory {
    found: Vec<Found>,
}

impl Inventory {
    /// Lists this installation's VMs in every recorded location, and reports each location
    /// that cannot be listed.
    pub(crate) async fn list(context: &Context) -> Self {
        let mut found = Vec::new();
        for location in context.records.locations() {
            let provider = context.providers.get(location.provider);
            let vms = match provider.inventory(&location.location, &context.owner).await {
                Ok(vms) => Some(vms),
                Err(err) => {
                    context.reporter.eprint(format!(
                        "listing the {} VMs in {} failed: {}",
                        location.provider,
                        location.location,
                        error_chain(err.as_ref())
                    ));
                    None
                }
            };
            found.push(Found { location, vms });
        }
        Self { found }
    }

    /// Returns an inventory of every recorded location that lists nothing, as a pass that was
    /// cut short knows nothing.
    pub(crate) fn unknown(context: &Context) -> Self {
        let found = context
            .records
            .locations()
            .into_iter()
            .map(|location| Found {
                location,
                vms: None,
            })
            .collect();
        Self { found }
    }

    /// Keeps only the VMs whose names `eligible` accepts.
    pub(crate) fn retain(&mut self, eligible: impl Fn(&str) -> bool) {
        for vms in self.found.iter_mut().filter_map(|found| found.vms.as_mut()) {
            vms.retain(|name| eligible(name));
        }
    }

    /// Deletes every VM listed, one at a time, and returns what is left: the VMs whose
    /// deletion failed, and the locations that could not be listed.
    pub(crate) async fn delete(mut self, context: &Context) -> Self {
        for Found { location, vms } in &mut self.found {
            let Some(vms) = vms else {
                continue;
            };
            let mut left = Vec::new();
            for name in vms.drain(..) {
                if !runner::delete_vm(context, location, &name).await {
                    left.push(name);
                }
            }
            *vms = left;
        }
        self
    }

    /// Returns whether the VM `name` is gone: every location was listed, and none holds it.
    ///
    /// Every location counts, as names are unique to this installation, so one location
    /// listing the VM is enough for it to exist.
    pub(crate) fn is_gone(&self, name: &str) -> bool {
        self.found.iter().all(|found| {
            found
                .vms
                .as_ref()
                .is_some_and(|vms| !vms.iter().any(|vm| vm == name))
        })
    }

    /// Returns the names of the VMs listed.
    pub(crate) fn names(&self) -> Vec<String> {
        self.found
            .iter()
            .filter_map(|found| found.vms.as_ref())
            .flatten()
            .cloned()
            .collect()
    }

    /// Returns one line for each VM listed and each location that could not be listed.
    pub(crate) fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for Found { location, vms } in &self.found {
            let LocationRecord { provider, location } = location;
            match vms {
                Some(vms) => {
                    lines.extend(
                        vms.iter()
                            .map(|name| format!("{provider} VM {name} in {location}")),
                    );
                }
                None => lines.push(format!("the {provider} VMs in {location}, not listed")),
            }
        }
        lines
    }
}

/// Deletes the VM a record of gh-runner 0.1 names, where the record says, and drops the record
/// once the VM is gone; returns whether it is gone.
pub(crate) async fn delete_recorded(context: &Context, vm: &VmRecord) -> bool {
    let VmRecord {
        name,
        provider,
        location,
    } = vm;
    let reporter = &context.reporter;
    let provider = context.providers.get(*provider);
    let deleted = match provider.locate(location.as_deref()).await {
        Ok(location) => provider.destroy(name, &location, Claim::Record).await,
        Err(err) => Err(err),
    };
    if let Err(err) = deleted {
        reporter.vm_eprint(
            name,
            format!("deleting the VM failed: {}", error_chain(err.as_ref())),
        );
        return false;
    }
    if let Err(err) = context.records.remove_vm(name) {
        reporter.vm_eprint(name, error_chain(&err));
    }
    reporter.vm_print(name, "VM deleted");
    true
}
