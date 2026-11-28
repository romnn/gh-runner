//! The data directory, its lock, and the cleanup records that let a later start delete
//! whatever a run left behind: the VMs, and the runner registrations.

use crate::config::ProviderKind;
use crate::github::Repository;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// A VM gh-runner created or is about to create.
///
/// It is written before the VM is created and removed once the VM is deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VmRecord {
    pub(crate) name: String,
    pub(crate) provider: ProviderKind,
    /// Where the provider keeps the VM, as passed to the provider.
    pub(crate) location: Option<String>,
}

/// A runner registration gh-runner requested and still has to delete.
///
/// It is written before the registration request is sent and removed once GitHub confirms
/// the runner is gone, or once it is certain the request created none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RegistrationRecord {
    /// The repository by id, which cleanup uses, and by name, for messages.
    pub(crate) repository: Repository,
    /// The runner's exact name.
    pub(crate) name: String,
    /// The runner's id, once the registration request returned it.
    pub(crate) runner_id: Option<u64>,
    /// When the registration was requested, in seconds since the Unix epoch.
    pub(crate) requested_at: u64,
}

/// Everything the records file holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    vms: Vec<VmRecord>,
    registrations: Vec<RegistrationRecord>,
}

/// The cleanup records, kept in memory and in a JSON file that every change rewrites.
#[derive(Debug)]
pub(crate) struct Records {
    path: PathBuf,
    state: Mutex<State>,
}

/// The data directory could not be prepared, locked, or its records read or written.
#[derive(Debug, thiserror::Error)]
pub enum RecordsError {
    /// Neither the state nor the data directory of this platform is known.
    #[error("cannot find a data directory for gh-runner")]
    NoDataDirectory,
    /// A file or directory operation failed.
    #[error("failed to access {path}")]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// Another `gh-runner up` holds the lock.
    #[error("another `gh-runner up` is running on this machine (it holds {path})")]
    Locked {
        /// The lock file.
        path: PathBuf,
    },
    /// The records file is not valid JSON of the expected shape.
    #[error(
        "the cleanup records in {path} are corrupt; delete the VMs and runners they name, then the file"
    )]
    Corrupt {
        /// The records file.
        path: PathBuf,
        /// The parse error.
        #[source]
        source: serde_json::Error,
    },
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> RecordsError + '_ {
    move |source| RecordsError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Returns gh-runner's data directory, creating it if needed.
///
/// It is `$XDG_STATE_HOME/gh-runner` (by default `~/.local/state/gh-runner`) on Linux,
/// `~/Library/Application Support/gh-runner` on macOS, and `%LOCALAPPDATA%\gh-runner` on
/// Windows.
///
/// # Errors
///
/// Returns [`RecordsError::NoDataDirectory`] when the platform names no such directory, and
/// [`RecordsError::Io`] when it cannot be created.
pub fn data_directory() -> Result<PathBuf, RecordsError> {
    let base = dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .ok_or(RecordsError::NoDataDirectory)?;
    let directory = base.join("gh-runner");
    std::fs::create_dir_all(&directory).map_err(io_error(&directory))?;
    Ok(directory)
}

/// Takes the lock that keeps two `gh-runner up` runs on one machine apart.
///
/// The lock lasts as long as the returned file is open.
pub(crate) fn lock(data_directory: &Path) -> Result<File, RecordsError> {
    let path = data_directory.join("lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(io_error(&path))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(RecordsError::Locked { path }),
        Err(std::fs::TryLockError::Error(source)) => Err(RecordsError::Io { path, source }),
    }
}

impl Records {
    /// Loads the records file in `data_directory`; a missing file holds no records.
    pub(crate) fn load(data_directory: &Path) -> Result<Self, RecordsError> {
        let path = data_directory.join("records.json");
        let state = match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|source| RecordsError::Corrupt {
                    path: path.clone(),
                    source,
                })?
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(source) => return Err(RecordsError::Io { path, source }),
        };
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    pub(crate) fn vms(&self) -> Vec<VmRecord> {
        self.state.lock().vms.clone()
    }

    pub(crate) fn registrations(&self) -> Vec<RegistrationRecord> {
        self.state.lock().registrations.clone()
    }

    pub(crate) fn has_vm(&self, name: &str) -> bool {
        self.state.lock().vms.iter().any(|vm| vm.name == name)
    }

    pub(crate) fn registration(&self, name: &str) -> Option<RegistrationRecord> {
        self.state
            .lock()
            .registrations
            .iter()
            .find(|registration| registration.name == name)
            .cloned()
    }

    /// Adds `vm` and saves it to disk before returning, so the VM may be created.
    pub(crate) fn add_vm(&self, vm: VmRecord) -> Result<(), RecordsError> {
        self.change(|state| state.vms.push(vm))
    }

    pub(crate) fn remove_vm(&self, name: &str) -> Result<(), RecordsError> {
        self.change(|state| state.vms.retain(|vm| vm.name != name))
    }

    /// Adds `registration` and saves it to disk before returning, so the request may be sent.
    pub(crate) fn add_registration(
        &self,
        registration: RegistrationRecord,
    ) -> Result<(), RecordsError> {
        self.change(|state| state.registrations.push(registration))
    }

    pub(crate) fn set_runner_id(&self, name: &str, runner_id: u64) -> Result<(), RecordsError> {
        self.change(|state| {
            for registration in state
                .registrations
                .iter_mut()
                .filter(|registration| registration.name == name)
            {
                registration.runner_id = Some(runner_id);
            }
        })
    }

    pub(crate) fn remove_registration(&self, name: &str) -> Result<(), RecordsError> {
        self.change(|state| {
            state
                .registrations
                .retain(|registration| registration.name != name);
        })
    }

    /// Applies `change` and saves the result; the records in memory change only once the
    /// file on disk has.
    fn change(&self, change: impl FnOnce(&mut State)) -> Result<(), RecordsError> {
        let mut state = self.state.lock();
        let mut changed = state.clone();
        change(&mut changed);
        self.save(&changed)?;
        *state = changed;
        Ok(())
    }

    /// Writes the records to a temporary file, flushes it to disk, renames it over the
    /// records file and flushes the directory, so neither a crash nor a power loss leaves a
    /// half-written or missing file.
    fn save(&self, state: &State) -> Result<(), RecordsError> {
        let json = serde_json::to_vec_pretty(state).map_err(|source| RecordsError::Corrupt {
            path: self.path.clone(),
            source,
        })?;
        let temporary = self.path.with_extension("json.tmp");
        let mut file = File::create(&temporary).map_err(io_error(&temporary))?;
        file.write_all(&json).map_err(io_error(&temporary))?;
        file.sync_all().map_err(io_error(&temporary))?;
        std::fs::rename(&temporary, &self.path).map_err(io_error(&self.path))?;
        // Flushing the directory makes the rename durable; the standard library offers no
        // way to do that on Windows.
        #[cfg(unix)]
        {
            let directory = self.path.parent().unwrap_or(Path::new("."));
            File::open(directory)
                .and_then(|directory| directory.sync_all())
                .map_err(io_error(directory))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Records, RecordsError, RegistrationRecord, VmRecord, lock};
    use crate::config::ProviderKind;
    use crate::github::{Repository, RepositoryId};
    use googletest::prelude::*;

    fn vm(name: &str) -> VmRecord {
        VmRecord {
            name: name.to_owned(),
            provider: ProviderKind::Incus,
            location: Some("gh-runner".to_owned()),
        }
    }

    fn registration(name: &str) -> RegistrationRecord {
        RegistrationRecord {
            repository: Repository {
                id: RepositoryId(1),
                name: "o/r".parse().unwrap(),
            },
            name: name.to_owned(),
            runner_id: None,
            requested_at: 1_000,
        }
    }

    /// Every change is saved before the call returns, so a new load sees exactly the
    /// changes made so far.
    #[test]
    fn records_persist_across_loads() {
        let directory = tempfile::tempdir().unwrap();
        let records = Records::load(directory.path()).unwrap();
        assert_that!(records.vms(), is_empty());

        records.add_vm(vm("first")).unwrap();
        records.add_vm(vm("second")).unwrap();
        records.remove_vm("first").unwrap();
        records.add_registration(registration("first")).unwrap();
        records.add_registration(registration("second")).unwrap();
        records.set_runner_id("second", 42).unwrap();
        records.remove_registration("first").unwrap();

        let reloaded = Records::load(directory.path()).unwrap();
        assert_that!(reloaded.vms(), elements_are![eq(&vm("second"))]);
        let mut expected = registration("second");
        expected.runner_id = Some(42);
        assert_that!(reloaded.registrations(), elements_are![eq(&expected)]);
    }

    #[test]
    fn corrupt_records_are_an_error() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("records.json"), "{").unwrap();
        assert_that!(
            Records::load(directory.path()),
            err(matches_pattern!(RecordsError::Corrupt { .. }))
        );
    }

    #[test]
    fn a_second_lock_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let held = lock(directory.path()).unwrap();
        assert_that!(
            lock(directory.path()),
            err(matches_pattern!(RecordsError::Locked { .. }))
        );
        drop(held);
        assert!(lock(directory.path()).is_ok());
    }
}
