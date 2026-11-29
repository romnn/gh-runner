//! The host's cache of runner packages, which it copies into every VM.

use crate::config::RepositoryName;
use crate::github::{GitHub, GitHubError};
use crate::provider::{Arch, GuestOs};
use crate::report::Reporter;
use std::path::PathBuf;

/// A runner package could not be provided.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PackageError {
    #[error(transparent)]
    GitHub(#[from] GitHubError),
    #[error("GitHub offers no runner package for {os} on {arch}")]
    Missing {
        os: &'static str,
        arch: &'static str,
    },
    #[error("the runner package name {0:?} is not a plain file name")]
    FileName(String),
    #[error("failed to store the runner package in {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Runner packages, downloaded once each into a directory keyed by file name.
#[derive(Debug)]
pub(crate) struct Packages {
    directory: PathBuf,
    /// Serializes downloads, so two launches never fetch the same package at once.
    download: tokio::sync::Mutex<()>,
}

impl Packages {
    pub(crate) fn new(data_directory: &std::path::Path) -> Self {
        Self {
            directory: data_directory.join("runner-packages"),
            download: tokio::sync::Mutex::new(()),
        }
    }

    /// Returns the current runner package for `os` and `arch`, downloading and verifying it
    /// on first use, and reports a failed cleanup of a partial download to `reporter`.
    pub(crate) async fn get(
        &self,
        github: &GitHub,
        reporter: &Reporter,
        repository: &RepositoryName,
        os: GuestOs,
        arch: Arch,
    ) -> Result<PathBuf, PackageError> {
        let os_name = match os {
            GuestOs::Linux => "linux",
            GuestOs::MacOs => "osx",
            GuestOs::Windows => "win",
        };
        let arch_name = match arch {
            Arch::X64 => "x64",
            Arch::Arm64 => "arm64",
        };
        let downloads = github.runner_downloads(repository).await?;
        let download = downloads
            .into_iter()
            .find(|download| download.os == os_name && download.architecture == arch_name)
            .ok_or(PackageError::Missing {
                os: os_name,
                arch: arch_name,
            })?;
        if download.filename.contains(['/', '\\']) || download.filename.starts_with('.') {
            return Err(PackageError::FileName(download.filename));
        }

        let path = self.directory.join(&download.filename);
        let _serialized = self.download.lock().await;
        // A package is only renamed into place once verified, so one that exists is complete.
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Ok(path);
        }
        let io_error = |path: &PathBuf| {
            let path = path.clone();
            move |source| PackageError::Io { path, source }
        };
        tokio::fs::create_dir_all(&self.directory)
            .await
            .map_err(io_error(&self.directory))?;
        let partial = path.with_extension("partial");
        if let Err(err) = github.download(&download, &partial).await {
            if let Err(remove_err) = tokio::fs::remove_file(&partial).await {
                reporter.eprint(format!(
                    "failed to remove {}: {remove_err}",
                    partial.display()
                ));
            }
            return Err(err.into());
        }
        tokio::fs::rename(&partial, &path)
            .await
            .map_err(io_error(&path))?;
        Ok(path)
    }
}
