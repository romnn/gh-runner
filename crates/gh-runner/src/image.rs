//! `gh-runner image build`, which runs one of the recipe scripts embedded in the binary, and
//! `gh-runner image ls`, which lists the images they built.

use clap::ValueEnum;
use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use gh_runner_core::config::{ConfigFiles, HostResources, ProviderKind, Sources};
use serde::Deserialize;
use std::fs::File;
use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

/// A base image gh-runner has a recipe for.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum Recipe {
    /// Ubuntu 22.04 with the software of GitHub's ubuntu-22.04 runners, as the incus image
    /// gh-runner/ubuntu22.
    Ubuntu22,
    /// Windows Server 2025 with the software of GitHub's windows-2025 runners, as the incus image
    /// gh-runner/win25.
    Win25,
    /// macOS Sequoia from Cirrus Labs' runner image, as the tart VM gh-runner-macos-sequoia.
    MacosSequoia,
}

/// A file a recipe's script reads beside it.
struct RecipeFile {
    /// The path relative to the script's directory.
    path: &'static str,
    contents: &'static str,
}

const INCUS_HELPERS: RecipeFile = RecipeFile {
    path: "incus.sh",
    contents: include_str!("../recipes/incus.sh"),
};

/// The provider whose recipes this host builds: tart on a Mac, incus elsewhere.
const HOST_PROVIDER: ProviderKind = if cfg!(target_os = "macos") {
    ProviderKind::Tart
} else {
    ProviderKind::Incus
};

impl Recipe {
    fn provider(self) -> ProviderKind {
        match self {
            Self::Ubuntu22 | Self::Win25 => ProviderKind::Incus,
            Self::MacosSequoia => ProviderKind::Tart,
        }
    }

    /// Returns the name of the image the recipe builds: an incus alias or a tart VM.
    fn image(self) -> &'static str {
        match self {
            Self::Ubuntu22 => "gh-runner/ubuntu22",
            Self::Win25 => "gh-runner/win25",
            Self::MacosSequoia => "gh-runner-macos-sequoia",
        }
    }

    /// Returns whether the recipe gets the GitHub token of `gh-runner up`: the ubuntu22 build's
    /// downloads look up releases through GitHub's API, which answers only 60 requests an hour
    /// without a token.
    fn needs_github_token(self) -> bool {
        matches!(self, Self::Ubuntu22)
    }

    fn script(self) -> &'static str {
        match self {
            Self::Ubuntu22 => include_str!("../recipes/ubuntu22.sh"),
            Self::Win25 => include_str!("../recipes/win25.sh"),
            Self::MacosSequoia => include_str!("../recipes/macos-sequoia.sh"),
        }
    }

    fn files(self) -> &'static [RecipeFile] {
        match self {
            Self::Ubuntu22 => &[
                INCUS_HELPERS,
                RecipeFile {
                    path: "ubuntu22/ssh.pkr.hcl",
                    contents: include_str!("../recipes/ubuntu22/ssh.pkr.hcl"),
                },
                RecipeFile {
                    path: "ubuntu22/build.ubuntu-22_04.pkr.hcl.patch",
                    contents: include_str!("../recipes/ubuntu22/build.ubuntu-22_04.pkr.hcl.patch"),
                },
                RecipeFile {
                    path: "ubuntu22/install.sh.patch",
                    contents: include_str!("../recipes/ubuntu22/install.sh.patch"),
                },
            ],
            Self::Win25 => &[
                INCUS_HELPERS,
                RecipeFile {
                    path: "win25/autounattend.xml",
                    contents: include_str!("../recipes/win25/autounattend.xml"),
                },
                RecipeFile {
                    path: "win25/firstlogon.ps1",
                    contents: include_str!("../recipes/win25/firstlogon.ps1"),
                },
                RecipeFile {
                    path: "win25/ssh.pkr.hcl",
                    contents: include_str!("../recipes/win25/ssh.pkr.hcl"),
                },
                RecipeFile {
                    path: "win25/build.windows-2025.pkr.hcl.patch",
                    contents: include_str!("../recipes/win25/build.windows-2025.pkr.hcl.patch"),
                },
                RecipeFile {
                    path: "win25/WindowsFeatures.Tests.ps1.patch",
                    contents: include_str!("../recipes/win25/WindowsFeatures.Tests.ps1.patch"),
                },
                RecipeFile {
                    path: "win25/settle.ps1",
                    contents: include_str!("../recipes/win25/settle.ps1"),
                },
            ],
            Self::MacosSequoia => &[],
        }
    }
}

/// Builds the base image of `recipe` into the storage pool or tart home the config files of
/// `sources` name, or the provider's default.
///
/// The recipe works in `images/<recipe>` in the data directory, which holds what it downloads,
/// and gh-runner holds a lock there until the recipe's script and every command it started
/// have ended.
pub(crate) fn build(recipe: Recipe, sources: Sources) -> eyre::Result<()> {
    let name = recipe
        .to_possible_value()
        .ok_or_eyre("the recipe has no name")?;
    let location =
        ConfigFiles::read(sources)?.location(recipe.provider(), &HostResources::detect()?);
    let data_directory = gh_runner_core::data_directory()?;
    let key = gh_runner_core::ssh_key(&data_directory)?;
    let work = data_directory.join("images").join(name.get_name());
    std::fs::create_dir_all(&work)
        .wrap_err_with(|| format!("failed to create {}", work.display()))?;
    let _lock = lock(&work, name.get_name())?;

    // Write the script and its files
    let recipe_directory = work.join("recipe");
    let script = recipe_directory.join("build.sh");
    write(&script, recipe.script())?;
    for file in recipe.files() {
        write(&recipe_directory.join(file.path), file.contents)?;
    }

    let mut command = Command::new("bash");
    command
        .arg(&script)
        .env("GH_RUNNER_KEY", &key)
        .env("GH_RUNNER_WORK", &work);
    if let Some(location) = location {
        let variable = match recipe.provider() {
            ProviderKind::Incus => "GH_RUNNER_STORAGE_POOL",
            ProviderKind::Tart => "TART_HOME",
        };
        command.env(variable, location);
    }
    run(command, name.get_name(), recipe.needs_github_token())
}

/// A built base image.
#[derive(Debug, PartialEq, Eq)]
struct Image {
    name: String,
    /// The size in bytes, if the provider reports it.
    size: Option<u64>,
    /// The UTC date it was built, as `YYYY-MM-DD`, if known.
    created: Option<String>,
}

/// An image as `incus image list --format json` describes it.
#[derive(Deserialize)]
struct IncusImage {
    aliases: Vec<IncusAlias>,
    size: u64,
    /// An RFC 3339 timestamp in UTC.
    uploaded_at: String,
}

#[derive(Deserialize)]
struct IncusAlias {
    name: String,
}

/// A local VM as `tart list --source local --format json` describes it.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TartVm {
    name: String,
    /// The space it takes on disk, in GB.
    size: Option<u64>,
}

/// Prints the base images this host's recipes built, with their sizes and dates.
///
/// On a Mac, tart's home comes from the config files of `sources`, and otherwise is tart's
/// own.
pub(crate) fn list(sources: Sources) -> eyre::Result<()> {
    let names: Vec<&str> = Recipe::value_variants()
        .iter()
        .filter(|recipe| recipe.provider() == HOST_PROVIDER)
        .map(|recipe| recipe.image())
        .collect();
    let images = match HOST_PROVIDER {
        ProviderKind::Incus => {
            let json = output(Command::new("incus").args(["image", "list", "--format", "json"]))?;
            incus_images(&json, &names)?
        }
        ProviderKind::Tart => {
            let home =
                ConfigFiles::read(sources)?.location(ProviderKind::Tart, &HostResources::detect()?);
            let home = home.as_deref();
            let mut command = Command::new("tart");
            command.args(["list", "--source", "local", "--format", "json"]);
            if let Some(home) = home {
                command.env("TART_HOME", home);
            }
            let mut images = tart_images(&output(&mut command)?, &names)?;
            for image in &mut images {
                // tart lists no creation time, but its VM directory has one.
                image.created = home
                    .and_then(|home| {
                        std::fs::metadata(Path::new(home).join("vms").join(&image.name)).ok()
                    })
                    .and_then(|metadata| metadata.created().ok())
                    .map(utc_date);
            }
            images
        }
    };
    if images.is_empty() {
        println!("no base images built yet; build one with `gh-runner image build <recipe>`");
        return Ok(());
    }
    let unknown = || "unknown".to_owned();
    let rows: Vec<[String; 3]> = images
        .into_iter()
        .map(|image| {
            [
                image.name,
                image.size.map_or_else(unknown, gigabytes),
                image.created.unwrap_or_else(unknown),
            ]
        })
        .collect();
    print!(
        "{}",
        gh_runner_core::status::table(["IMAGE", "SIZE", "CREATED"], &rows)
    );
    Ok(())
}

/// Returns the images among `json`, the output of `incus image list --format json`, with one
/// of the aliases `names`, in the order of `names`.
fn incus_images(json: &str, names: &[&str]) -> eyre::Result<Vec<Image>> {
    let listed: Vec<IncusImage> =
        serde_json::from_str(json).wrap_err("unexpected output from `incus image list`")?;
    Ok(names
        .iter()
        .filter_map(|name| {
            let image = listed
                .iter()
                .find(|image| image.aliases.iter().any(|alias| alias.name == *name))?;
            Some(Image {
                name: (*name).to_owned(),
                size: Some(image.size),
                created: image.uploaded_at.get(..10).map(str::to_owned),
            })
        })
        .collect())
}

/// Returns the VMs among `json`, the output of `tart list --source local --format json`, named
/// one of `names`, in the order of `names`, without their dates.
fn tart_images(json: &str, names: &[&str]) -> eyre::Result<Vec<Image>> {
    let listed: Vec<TartVm> =
        serde_json::from_str(json).wrap_err("unexpected output from `tart list`")?;
    Ok(names
        .iter()
        .filter_map(|name| {
            let vm = listed.iter().find(|vm| vm.name == *name)?;
            Some(Image {
                name: vm.name.clone(),
                size: vm.size.map(|gigabytes| gigabytes * 1_000_000_000),
                created: None,
            })
        })
        .collect())
}

/// Runs `command` and returns its standard output.
fn output(command: &mut Command) -> eyre::Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command
        .stdin(std::process::Stdio::null())
        .output()
        .wrap_err_with(|| format!("failed to run {program}; is it installed?"))?;
    if !output.status.success() {
        eyre::bail!(
            "{program} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).wrap_err_with(|| format!("{program} printed invalid UTF-8"))
}

/// Formats `bytes` in GB with one decimal, such as `27.9 GB`.
fn gigabytes(bytes: u64) -> String {
    let tenths = bytes / 100_000_000;
    format!("{}.{} GB", tenths / 10, tenths % 10)
}

/// Returns the UTC date of `time` as `YYYY-MM-DD`.
fn utc_date(time: SystemTime) -> String {
    time::OffsetDateTime::from(time).date().to_string()
}

/// Takes the lock that keeps a second build of the same recipe from deleting this build's VM and
/// files; it lasts as long as the returned file is open.
fn lock(work: &Path, name: &str) -> eyre::Result<File> {
    let path = work.join("lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .wrap_err_with(|| format!("failed to open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(eyre::eyre!(
            "another `gh-runner image build {name}` is running (it holds {})",
            path.display()
        )),
        Err(std::fs::TryLockError::Error(err)) => {
            Err(err).wrap_err_with(|| format!("failed to lock {}", path.display()))
        }
    }
}

fn write(path: &Path, contents: &str) -> eyre::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::write(path, contents).wrap_err_with(|| format!("failed to write {}", path.display()))
}

/// How often to check whether the commands a recipe's script started have exited after it.
#[cfg(unix)]
const GROUP_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Runs the recipe's script to its end, with the token of `gh-runner up` in
/// `GH_RUNNER_GITHUB_TOKEN` when `github_token` says so.
///
/// The script runs in its own process group, which holds every command it starts.
/// gh-runner passes an interrupt or termination on to the whole group, so the script and its
/// build stop together, and keeps waiting, and holding the lock, until every process in the
/// group has exited.
#[cfg(unix)]
fn run(mut command: Command, name: &str, github_token: bool) -> eyre::Result<()> {
    use std::io::Write as _;
    use std::os::unix::process::CommandExt as _;
    use tokio::signal::unix::{SignalKind, signal};

    // A process outside the terminal's foreground group stops when it reads from the
    // terminal, and the script needs no input.
    command.process_group(0).stdin(std::process::Stdio::null());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .wrap_err("failed to start the async runtime")?;
    let status = runtime.block_on(async {
        if github_token {
            let token = gh_runner_core::github::token(std::env::var("GH_TOKEN").ok()).await?;
            command.env("GH_RUNNER_GITHUB_TOKEN", token);
        }
        // Listening for these signals replaces their default action, which would end gh-runner
        // and release the lock while the script still runs.
        // In a group of its own the script no longer gets the terminal's interrupt itself.
        let mut interrupts =
            signal(SignalKind::interrupt()).wrap_err("failed to listen for interrupts")?;
        let mut terminations =
            signal(SignalKind::terminate()).wrap_err("failed to listen for terminations")?;
        let mut child = tokio::process::Command::from(command)
            .spawn()
            .wrap_err("failed to run bash")?;
        // The group's id is the script's process id, and stays in use while any process of
        // the group is alive.
        let group = child.id().ok_or_eyre("bash exited before it started")?;
        let status = loop {
            let signal = tokio::select! {
                status = child.wait() => break status.wrap_err("failed to wait for bash")?,
                _ = interrupts.recv() => "-INT",
                _ = terminations.recv() => "-TERM",
            };
            kill(signal, group).await;
        };
        // A command the script started can outlive it, such as a build VM's tool that has
        // not stopped yet, and a second build must not start beside it.
        // A failed write must not panic and skip the wait below.
        if kill("-0", group).await {
            writeln!(
                std::io::stderr(),
                "waiting for the commands of the {name} recipe to exit"
            )
            .ok();
        }
        while kill("-0", group).await {
            let signal = tokio::select! {
                () = tokio::time::sleep(GROUP_CHECK_INTERVAL) => continue,
                _ = interrupts.recv() => "-INT",
                _ = terminations.recv() => "-TERM",
            };
            kill(signal, group).await;
        }
        eyre::Ok(status)
    })?;
    if status.success() {
        Ok(())
    } else {
        eyre::bail!("the {name} recipe failed with {status}")
    }
}

/// Sends `signal`, an option of `kill` such as `-TERM`, to every process in the process group
/// `group`, and returns whether one received it; `-0` only checks that one exists.
#[cfg(unix)]
async fn kill(signal: &str, group: u32) -> bool {
    use std::io::Write as _;

    let result = tokio::process::Command::new("kill")
        .args([signal, "--", &format!("-{group}")])
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    match result {
        Ok(status) => status.success(),
        Err(err) => {
            writeln!(
                std::io::stderr(),
                "failed to run kill {signal} -- -{group}: {err}"
            )
            .ok();
            false
        }
    }
}

#[cfg(not(unix))]
fn run(_command: Command, _name: &str, _github_token: bool) -> eyre::Result<()> {
    eyre::bail!("image recipes run on Linux and macOS")
}

#[cfg(test)]
mod tests {
    use super::{Image, incus_images, tart_images, utc_date};
    use color_eyre::eyre;
    use std::time::{Duration, UNIX_EPOCH};

    /// Only the final aliases count: the staged `-new` alias of a build, the Windows base
    /// install and other projects' images do not.
    #[test]
    fn incus_lists_the_final_aliases_only() -> eyre::Result<()> {
        let json = r#"[
            {"aliases": [{"name": "gh-runner/ubuntu22-new", "description": ""}], "size": 1, "uploaded_at": "2026-11-28T19:00:00Z"},
            {"aliases": [{"name": "gh-runner/win25-base-26100.32230", "description": ""}], "size": 2, "uploaded_at": "2026-11-27T10:00:00Z"},
            {"aliases": [{"name": "other/ubuntu22", "description": ""}], "size": 3, "uploaded_at": "2026-11-26T10:00:00Z"},
            {"aliases": [], "size": 4, "uploaded_at": "2026-11-25T10:00:00Z"},
            {"aliases": [{"name": "gh-runner/ubuntu22", "description": ""}], "size": 27943643188, "uploaded_at": "2026-11-28T19:15:26.879621148Z"}
        ]"#;
        assert_eq!(
            incus_images(json, &["gh-runner/ubuntu22", "gh-runner/win25"])?,
            [Image {
                name: "gh-runner/ubuntu22".to_owned(),
                size: Some(27_943_643_188),
                created: Some("2026-11-28".to_owned()),
            }]
        );
        Ok(())
    }

    /// Only the finished VM counts: not a runner VM cloned from it, the build VM, or the
    /// earlier VM a build moves aside.
    #[test]
    fn tart_lists_the_finished_vm_only() -> eyre::Result<()> {
        let json = r#"[
            {"Source": "local", "Name": "gh-runner-build-macos-sequoia", "Disk": 220, "Size": 110, "State": "running"},
            {"Source": "local", "Name": "gh-runner-macos-sequoia-earlier", "Disk": 220, "Size": 100, "State": "stopped"},
            {"Source": "local", "Name": "gh-runner-mac-macos-sequoia-8c-16g-a1b2c3d4e5f6", "Disk": 220, "Size": 5, "State": "running"},
            {"Source": "local", "Name": "gh-runner-macos-sequoia", "Disk": 220, "Size": 105, "State": "stopped"}
        ]"#;
        assert_eq!(
            tart_images(json, &["gh-runner-macos-sequoia"])?,
            [Image {
                name: "gh-runner-macos-sequoia".to_owned(),
                size: Some(105_000_000_000),
                created: None,
            }]
        );
        Ok(())
    }

    #[test]
    fn dates_are_utc_calendar_days() {
        // 2026-11-28T19:15:26Z
        let built = UNIX_EPOCH + Duration::from_secs(1_795_893_326);
        assert_eq!(utc_date(built), "2026-11-28");
    }

    /// A command the script leaves running keeps the build waiting, and so holding its lock,
    /// after the script itself has exited.
    #[cfg(unix)]
    #[test]
    fn the_build_waits_for_commands_that_outlive_the_script() -> eyre::Result<()> {
        use super::run;
        use std::process::Command;
        use std::time::Instant;

        let mut command = Command::new("bash");
        command.args(["-c", "sleep 1 &"]);
        let started = Instant::now();
        run(command, "test", false)?;
        assert!(started.elapsed() >= Duration::from_secs(1));
        Ok(())
    }
}
