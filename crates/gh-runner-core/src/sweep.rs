//! Reconciliation: listing this installation's VMs in every recorded location, and deleting
//! those no runner task protects.
//!
//! It is the one way leftovers are deleted: a VM whose runner task ended before deleting it, a
//! VM a cancelled creation published late, and a VM an earlier run left.

use crate::error_chain;
use crate::provider::Claim;
use crate::records::{LocationRecord, VmRecord};
use crate::runner::{self, Context};
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;
use tokio::time::Instant;

/// What a pass found and did in one location.
pub(crate) struct Swept {
    location: LocationRecord,
    /// What the listing returned and what was deleted, or `None` when the location could not
    /// be listed by the deadline.
    listed: Option<Listed>,
}

/// The VMs a successful listing returned, and those of them a pass deleted.
struct Listed {
    /// Every VM listed, those a runner task protected included.
    vms: Vec<String>,
    deleted: Vec<String>,
}

impl Swept {
    /// Returns whether this pass shows the VM `name` in `location` gone: the location was
    /// listed, and the listing did not hold the VM or the pass deleted it.
    pub(crate) fn shows_gone(&self, location: &LocationRecord, name: &str) -> bool {
        self.location == *location
            && self.listed.as_ref().is_some_and(|Listed { vms, deleted }| {
                !vms.iter().any(|vm| vm == name) || deleted.iter().any(|vm| vm == name)
            })
    }

    /// Returns the VMs listed and not deleted.
    fn left(&self) -> impl Iterator<Item = &String> {
        self.listed
            .iter()
            .flat_map(|Listed { vms, deleted }| vms.iter().filter(|vm| !deleted.contains(vm)))
    }
}

/// Lists this installation's VMs in every recorded location and deletes each one `protected`
/// does not accept, all locations at once and every VM of a location at once, and returns
/// once each is done or `deadline` has passed.
///
/// A location's VMs are deleted as soon as its own listing returns, so a location that hangs
/// holds up no other.
/// `protected` decides once a listing returned, so it sees the runner tasks of that moment.
/// Each location that cannot be listed, and each VM that cannot be deleted, is reported.
pub(crate) async fn sweep(
    context: &Context,
    deadline: Instant,
    protected: &(impl Fn(&str) -> bool + Sync),
) -> Vec<Swept> {
    let locations = context.records.locations();
    join_all(
        locations
            .into_iter()
            .map(|location| sweep_location(context, location, deadline, protected)),
    )
    .await
}

async fn sweep_location(
    context: &Context,
    location: LocationRecord,
    deadline: Instant,
    protected: &(impl Fn(&str) -> bool + Sync),
) -> Swept {
    let reporter = &context.reporter;
    let provider = context.providers.get(location.provider);
    let listing = tokio::time::timeout_at(
        deadline,
        provider.inventory(&location.location, &context.owner),
    )
    .await;
    let vms = match listing {
        Ok(Ok(vms)) => vms,
        Ok(Err(err)) => {
            reporter.eprint(format!(
                "listing the {} VMs in {} failed: {}",
                location.provider,
                location.location,
                error_chain(err.as_ref())
            ));
            return Swept {
                location,
                listed: None,
            };
        }
        Err(_) => {
            reporter.eprint(format!(
                "listing the {} VMs in {} did not finish in time",
                location.provider, location.location
            ));
            return Swept {
                location,
                listed: None,
            };
        }
    };

    let eligible = vms.iter().filter(|name| !protected(name));
    // Each deletion returns the name of the VM it deleted.
    let deletions = eligible.map(|name| async {
        let deletion = runner::delete_vm(context, &location, name);
        let Ok(deleted) = tokio::time::timeout_at(deadline, deletion).await else {
            reporter.vm_eprint(name, "deleting the VM did not finish in time");
            return None;
        };
        deleted.then(|| name.clone())
    });
    let deleted = join_all(deletions).await.into_iter().flatten().collect();
    Swept {
        location,
        listed: Some(Listed { vms, deleted }),
    }
}

/// Returns the names of the VMs `swept` listed and did not delete.
pub(crate) fn left_names(swept: &[Swept]) -> Vec<String> {
    swept.iter().flat_map(Swept::left).cloned().collect()
}

/// Returns one line for each VM `swept` listed and did not delete.
///
/// A location that could not be listed is reported by [`sweep`] and left to the next pass.
pub(crate) fn describe(swept: &[Swept]) -> Vec<String> {
    swept
        .iter()
        .flat_map(|swept| {
            let LocationRecord { provider, location } = &swept.location;
            swept
                .left()
                .map(move |name| format!("{provider} VM {name} in {location}"))
        })
        .collect()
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

/// A future of [`join_all`], running or done.
enum Slot<F: Future> {
    Running(Pin<Box<F>>),
    Done(F::Output),
}

/// Runs every future of `futures` at once and returns their outputs in the same order.
async fn join_all<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut slots: Vec<Slot<F>> = futures
        .into_iter()
        .map(|future| Slot::Running(Box::pin(future)))
        .collect();
    std::future::poll_fn(|context| {
        let mut running = false;
        for slot in &mut slots {
            if let Slot::Running(future) = slot {
                match future.as_mut().poll(context) {
                    Poll::Ready(output) => *slot = Slot::Done(output),
                    Poll::Pending => running = true,
                }
            }
        }
        if running {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    slots
        .into_iter()
        .filter_map(|slot| match slot {
            Slot::Done(output) => Some(output),
            Slot::Running(_) => None,
        })
        .collect()
}
