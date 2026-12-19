//! The GitHub REST API: the repositories the `gh` login can see, queued jobs, just-in-time
//! runner registrations, and runner packages.
//!
//! Polling requests, which list repositories and read demand, each wait a moment before they
//! go, and demand reads stop while the hourly rate limit is down to a reserve that the
//! listing, registrations and cleanup may spend.

use crate::config::{Label, RepositoryName, RunnerKind};
use crate::demand::Job;
use crate::status::RateLimitStatus;
use http_body_util::BodyExt as _;
use octocrab::Octocrab;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt as _;
use tokio::time::Instant;

/// The workflow run statuses whose runs can have queued jobs.
const ACTIVE_RUN_STATUSES: [&str; 5] = ["queued", "in_progress", "waiting", "pending", "requested"];

/// A response of octocrab's raw requests.
type Response = http::Response<http_body_util::combinators::BoxBody<bytes::Bytes, octocrab::Error>>;

/// The largest page GitHub serves.
const PER_PAGE: usize = 100;

/// The wait after a 429 response or a secondary rate limit that does not say how long to
/// wait.
const DEFAULT_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);

/// The first page of the repositories the `gh` login can see, of the largest size,
/// [`PER_PAGE`].
const REPOSITORIES_URL: &str = "/user/repos?per_page=100";

/// How long a polling request waits before it goes.
const POLL_SPACING: Duration = Duration::from_millis(250);

/// The requests of the hourly rate limit that demand reads leave to the listing,
/// registrations and cleanup.
const RATE_LIMIT_RESERVE: u64 = 500;

/// A GitHub request that failed.
#[derive(Debug, thiserror::Error)]
pub enum GitHubError {
    /// Neither `gh auth token` nor `GH_TOKEN` gave a token.
    #[error("no GitHub token: log in with `gh auth login` or set GH_TOKEN")]
    NoToken,
    /// The request could not be sent or its response not read.
    #[error("the GitHub request failed")]
    Http(#[source] octocrab::Error),
    /// GitHub asked to wait before the next request.
    #[error("the GitHub rate limit is reached; retrying in {}s", wait.as_secs())]
    RateLimited {
        /// How long to wait.
        wait: Duration,
    },
    /// A demand read was not sent, because the rate limit is down to the reserve the listing,
    /// registrations and cleanup keep.
    #[error("the GitHub rate limit is down to its reserve until it resets")]
    RateLimitReserve,
    /// A request of a demand read was not sent during a rate-limit backoff, as what the read
    /// counted so far would age while it waited.
    #[error("a demand read was not sent during a GitHub rate-limit backoff")]
    DemandBackoff,
    /// GitHub answered with an error status.
    #[error("status {status} from GitHub for {path}: {message}")]
    Status {
        /// The HTTP status code.
        status: u16,
        /// The request path.
        path: String,
        /// GitHub's message.
        message: String,
    },
    /// GitHub's response did not have the expected shape.
    #[error("unexpected response from GitHub for {path}")]
    Json {
        /// The request path.
        path: String,
        /// The parse error.
        #[source]
        source: serde_json::Error,
    },
    /// A downloaded runner package did not match its checksum.
    #[error("the runner package {file_name} does not match its SHA-256 checksum")]
    Checksum {
        /// The package's file name.
        file_name: String,
    },
    /// A downloaded runner package could not be written.
    #[error("failed to write {path}")]
    Write {
        /// The file.
        path: std::path::PathBuf,
        /// The error.
        #[source]
        source: std::io::Error,
    },
}

/// Returns the GitHub token: the output of `gh auth token`, or else `env_token`, the value of
/// `GH_TOKEN`.
///
/// # Errors
///
/// Returns [`GitHubError::NoToken`] when neither gives a token.
pub async fn token(env_token: Option<String>) -> Result<String, GitHubError> {
    // A caller that stops waiting, as on an interrupt, kills `gh` with the dropped future.
    let output = tokio::process::Command::new("gh")
        .args(["auth", "token"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    if let Ok(output) = output
        && output.status.success()
        && let Ok(token) = String::from_utf8(output.stdout)
        && !token.trim().is_empty()
    {
        return Ok(token.trim().to_owned());
    }
    env_token
        .filter(|token| !token.trim().is_empty())
        .ok_or(GitHubError::NoToken)
}

/// A just-in-time runner configuration.
pub(crate) struct JitConfig {
    pub(crate) runner_id: u64,
    /// The base64 configuration `run.sh --jitconfig` takes; a secret.
    pub(crate) encoded: String,
}

/// The result of deleting a runner registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Deletion {
    /// GitHub deleted the registration.
    Deleted,
    /// GitHub answered 404, which it does both for a runner that does not exist and for a
    /// repository that is gone or that the `gh` login can no longer see.
    NotFound,
    /// GitHub refused because the runner is running a job.
    Busy,
}

/// GitHub's numeric id of a repository, which stays when the repository is renamed and differs
/// for a new repository of the same name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct RepositoryId(pub(crate) u64);

/// A repository runners are registered in: its id, and its full name as GitHub writes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Repository {
    pub(crate) id: RepositoryId,
    pub(crate) name: RepositoryName,
}

/// A repository as GitHub lists it for the `gh` login.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct ListedRepository {
    pub(crate) id: RepositoryId,
    pub(crate) full_name: RepositoryName,
    /// `public`, `private` or `internal`.
    pub(crate) visibility: String,
    #[serde(default)]
    pub(crate) permissions: Permissions,
}

/// What the `gh` login may do in a repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct Permissions {
    pub(crate) admin: bool,
}

impl ListedRepository {
    pub(crate) fn is_public(&self) -> bool {
        self.visibility == "public"
    }

    /// Returns whether runners of `kind` may run jobs of this repository: the `gh` login
    /// administers it, which registering runners needs, and it is private, or public and `kind`
    /// lists its id.
    /// Without a kind, as for a registration record whose kind the config no longer has, only a
    /// private repository qualifies.
    pub(crate) fn is_eligible_for(&self, kind: Option<&RunnerKind>) -> bool {
        self.is_eligible_with(kind.is_some_and(|kind| kind.allows_public(self.id.0)))
    }

    /// Returns whether runners may run jobs of this repository when they have `public_consent`
    /// for it, as [`ListedRepository::is_eligible_for`] decides for a kind.
    pub(crate) fn is_eligible_with(&self, public_consent: bool) -> bool {
        self.permissions.admin
            && (self.visibility == "private" || (self.is_public() && public_consent))
    }

    pub(crate) fn repository(&self) -> Repository {
        Repository {
            id: self.id,
            name: self.full_name.clone(),
        }
    }
}

/// The repositories the `gh` login can see.
#[derive(Debug)]
pub(crate) struct Listing {
    /// Every repository when `error` is `None`, and else those of the pages read before it.
    pub(crate) rows: Vec<ListedRepository>,
    /// Why the listing is incomplete.
    pub(crate) error: Option<GitHubError>,
}

/// One page of the listing.
struct ListingPage {
    repositories: Vec<ListedRepository>,
    /// The URL of the next page, or `None` on the last.
    next: Option<String>,
}

/// The responses of one repository's demand reads that fit on a single page, by URL, for
/// conditional requests: GitHub answers an unchanged list with 304, which costs no rate limit.
#[derive(Debug, Default)]
pub(crate) struct PageCache {
    pages: HashMap<String, CachedPage>,
}

#[derive(Debug)]
struct CachedPage {
    etag: String,
    body: bytes::Bytes,
}

/// How a GET is paced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pace {
    /// A demand read, which waits [`POLL_SPACING`] first and is not sent during a rate-limit
    /// backoff or while the rate limit is down to [`RATE_LIMIT_RESERVE`].
    Demand,
    /// A listing page, which waits [`POLL_SPACING`] first.
    Discovery,
    /// A registration, a cleanup or a package download, which goes at once.
    Lifecycle,
}

/// The rate limit as the latest response reported it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RateLimit {
    /// The requests allowed per hour, which only the status shows.
    limit: Option<u64>,
    remaining: u64,
    /// When the limit resets, in seconds since the Unix epoch.
    reset: u64,
}

/// A runner package for one OS and architecture.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct RunnerDownload {
    pub(crate) os: String,
    pub(crate) architecture: String,
    pub(crate) download_url: String,
    pub(crate) filename: String,
    pub(crate) sha256_checksum: String,
}

/// A GitHub client acting with the user's token.
#[derive(Debug)]
pub(crate) struct GitHub {
    client: Octocrab,
    /// Until when every request waits, after GitHub reported a rate limit.
    backoff_until: Mutex<Option<Instant>>,
    rate_limit: Mutex<Option<RateLimit>>,
}

#[derive(Deserialize)]
struct RunsPage {
    workflow_runs: Vec<Run>,
}

#[derive(Deserialize)]
struct Run {
    id: u64,
}

#[derive(Deserialize)]
struct JobsPage {
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct RunnersPage {
    runners: Vec<ListedRunner>,
}

/// A self-hosted runner as a repository's runner list describes it.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ListedRunner {
    id: u64,
    pub(crate) name: String,
    /// `online` or `offline`.
    pub(crate) status: String,
    pub(crate) busy: bool,
    pub(crate) labels: Vec<RunnerLabel>,
}

/// A label of a [`ListedRunner`].
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct RunnerLabel {
    pub(crate) name: String,
}

#[derive(Deserialize)]
struct Runner {
    id: u64,
}

#[derive(Deserialize)]
struct JitResponse {
    runner: Runner,
    encoded_jit_config: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: String,
}

impl GitHub {
    pub(crate) fn new(token: String) -> Result<Self, GitHubError> {
        Self::with_api("https://api.github.com", token)
    }

    /// Returns a client for the GitHub API at `api`, such as a test server.
    pub(crate) fn with_api(api: &str, token: String) -> Result<Self, GitHubError> {
        let client = Octocrab::builder()
            .base_uri(api)
            .map_err(GitHubError::Http)?
            .personal_token(token)
            .set_connect_timeout(Some(Duration::from_secs(30)))
            .set_read_timeout(Some(Duration::from_secs(60)))
            .build()
            .map_err(GitHubError::Http)?;
        Ok(Self {
            client,
            backoff_until: Mutex::new(None),
            rate_limit: Mutex::new(None),
        })
    }

    /// Lists the repositories the `gh` login can see, page by page, and passes each page to
    /// `on_page` before it asks for the next, so the safety rule can act on it at once.
    ///
    /// A failed page ends the listing with the rows read so far.
    /// The listing is never conditional, so every page shows the current visibility.
    pub(crate) async fn list_repositories(
        &self,
        mut on_page: impl FnMut(&[ListedRepository]),
    ) -> Listing {
        let mut rows = Vec::new();
        let mut url = REPOSITORIES_URL.to_owned();
        loop {
            match self.repositories_page(&url).await {
                Ok(ListingPage { repositories, next }) => {
                    on_page(&repositories);
                    rows.extend(repositories);
                    match next {
                        Some(next) => url = next,
                        None => return Listing { rows, error: None },
                    }
                }
                Err(err) => {
                    return Listing {
                        rows,
                        error: Some(err),
                    };
                }
            }
        }
    }

    async fn repositories_page(&self, url: &str) -> Result<ListingPage, GitHubError> {
        let response = self.get_response(url, Pace::Discovery, None).await?;
        let next = next_page(&response);
        let body = self.body(url, response).await?;
        Ok(ListingPage {
            repositories: parse(url, &body)?,
            next,
        })
    }

    /// Returns `repository` as GitHub describes it now, paced as the demand read it is part
    /// of, so it is not sent while the rate limit is down to its reserve.
    pub(crate) async fn repository(
        &self,
        repository: &RepositoryName,
    ) -> Result<ListedRepository, GitHubError> {
        self.get(&format!("/repos/{repository}"), Pace::Demand)
            .await
    }

    /// Returns the latest attempt's jobs of every workflow run of `repository` that is still
    /// active, which includes every queued job.
    ///
    /// The lists that fit on a single page are revalidated with the `ETag`s in `cache`, and a
    /// successful read leaves only its own lists there.
    pub(crate) async fn active_jobs(
        &self,
        repository: &RepositoryName,
        cache: &mut PageCache,
    ) -> Result<Vec<Job>, GitHubError> {
        let mut read = HashSet::new();
        let mut run_ids = BTreeSet::new();
        for status in ACTIVE_RUN_STATUSES {
            let url = first_page_url(&format!("/repos/{repository}/actions/runs?status={status}"));
            let runs = self
                .get_all(&url, Pace::Demand, Some(cache), |page: RunsPage| {
                    page.workflow_runs
                })
                .await?;
            read.insert(url);
            run_ids.extend(runs.into_iter().map(|run| run.id));
        }
        let mut jobs = Vec::new();
        // A job list is read even when its run list was unchanged, as the jobs change within
        // a run.
        for run_id in run_ids {
            let url = first_page_url(&format!(
                "/repos/{repository}/actions/runs/{run_id}/jobs?filter=latest"
            ));
            jobs.extend(
                self.get_all(&url, Pace::Demand, Some(cache), |page: JobsPage| page.jobs)
                    .await?,
            );
            read.insert(url);
        }
        cache.pages.retain(|url, _| read.contains(url));
        Ok(jobs)
    }

    /// Registers a just-in-time runner named `name` with the single label `label` in the
    /// default runner group, which runs its jobs in `work_folder`.
    ///
    /// It sends the request at once, without waiting for a rate-limit backoff: the caller
    /// checks [`GitHub::backing_off`] first, so it can decide whether to send at all once a
    /// wait is over.
    pub(crate) async fn generate_jit_config(
        &self,
        repository: &RepositoryName,
        name: &str,
        label: &Label,
        work_folder: &str,
    ) -> Result<JitConfig, GitHubError> {
        let path = format!("/repos/{repository}/actions/runners/generate-jitconfig");
        let body = serde_json::json!({
            "name": name,
            "runner_group_id": 1,
            "labels": [label.as_str()],
            "work_folder": work_folder,
        });
        let response = self
            .send(self.client._post(path.as_str(), Some(&body)))
            .await?;
        let response: JitResponse = parse(&path, &self.body(&path, response).await?)?;
        Ok(JitConfig {
            runner_id: response.runner.id,
            encoded: response.encoded_jit_config,
        })
    }

    /// Returns the id of the runner named exactly `name`, if it is registered.
    ///
    /// A successful listing is conclusive: a runner missing from it is not registered.
    /// The repository is named by id, so a new repository of the same name is never asked.
    pub(crate) async fn find_runner(
        &self,
        repository: RepositoryId,
        name: &str,
    ) -> Result<Option<u64>, GitHubError> {
        Ok(self
            .runners(repository)
            .await?
            .into_iter()
            .find(|runner| runner.name == name)
            .map(|runner| runner.id))
    }

    /// Deletes the runner registration `runner_id`.
    ///
    /// The repository is named by id, so a new repository of the same name never answers for
    /// it.
    pub(crate) async fn delete_runner(
        &self,
        repository: RepositoryId,
        runner_id: u64,
    ) -> Result<Deletion, GitHubError> {
        let RepositoryId(repository) = repository;
        let path = format!("/repositories/{repository}/actions/runners/{runner_id}");
        self.wait_for_backoff().await;
        let response = self
            .send(self.client._delete(path.as_str(), None::<&()>))
            .await?;
        match response.status().as_u16() {
            200..=299 => Ok(Deletion::Deleted),
            404 => Ok(Deletion::NotFound),
            _ => match self.error(&path, response).await {
                // GitHub refuses to delete a runner that runs a job with 422 and a message such
                // as "Bad request - Runner <name> is currently running a job and cannot be
                // deleted."
                GitHubError::Status {
                    status: 422,
                    message,
                    ..
                } if message.contains("running a job") => Ok(Deletion::Busy),
                err => Err(err),
            },
        }
    }

    /// Lists the runner packages of the current runner version.
    pub(crate) async fn runner_downloads(
        &self,
        repository: &RepositoryName,
    ) -> Result<Vec<RunnerDownload>, GitHubError> {
        self.get(
            &format!("/repos/{repository}/actions/runners/downloads"),
            Pace::Lifecycle,
        )
        .await
    }

    /// Downloads `download` into `path` and checks its SHA-256 checksum.
    ///
    /// The file is incomplete or wrong when this returns an error.
    pub(crate) async fn download(
        &self,
        download: &RunnerDownload,
        path: &std::path::Path,
    ) -> Result<(), GitHubError> {
        let write_error = |source| GitHubError::Write {
            path: path.to_owned(),
            source,
        };
        // The URL points at github.com, not the API, so octocrab sends no token with it.
        let response = self
            .get_response(&download.download_url, Pace::Lifecycle, None)
            .await?;
        if !response.status().is_success() {
            return Err(self.error(&download.download_url, response).await);
        }
        let mut file = tokio::fs::File::create(path).await.map_err(write_error)?;
        let mut hasher = Sha256::new();
        let mut body = response.into_body();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(GitHubError::Http)?;
            if let Some(data) = frame.data_ref() {
                hasher.update(data);
                file.write_all(data).await.map_err(write_error)?;
            }
        }
        file.flush().await.map_err(write_error)?;
        let checksum: String = hasher
            .finalize()
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 0xf])
            .filter_map(|nibble| char::from_digit(nibble.into(), 16))
            .collect();
        if checksum.eq_ignore_ascii_case(&download.sha256_checksum) {
            Ok(())
        } else {
            Err(GitHubError::Checksum {
                file_name: download.filename.clone(),
            })
        }
    }

    /// Returns the first 100 self-hosted runners of `repository`, as a demand read.
    pub(crate) async fn demand_runners(
        &self,
        repository: RepositoryId,
    ) -> Result<Vec<ListedRunner>, GitHubError> {
        let RepositoryId(repository) = repository;
        let url = first_page_url(&format!("/repositories/{repository}/actions/runners"));
        let page: RunnersPage = self.get(&url, Pace::Demand).await?;
        Ok(page.runners)
    }

    async fn runners(&self, repository: RepositoryId) -> Result<Vec<ListedRunner>, GitHubError> {
        let RepositoryId(repository) = repository;
        let url = first_page_url(&format!("/repositories/{repository}/actions/runners"));
        self.get_all(&url, Pace::Lifecycle, None, |page: RunnersPage| {
            page.runners
        })
        .await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, pace: Pace) -> Result<T, GitHubError> {
        let response = self.get_response(path, pace, None).await?;
        parse(path, &self.body(path, response).await?)
    }

    /// Fetches every page of a list from its first page at `url`, following each response's
    /// link to the next page.
    ///
    /// With a `cache`, a first page that is the whole list is revalidated with its `ETag` and
    /// kept there; the pages of a longer list are always fetched in full and never kept, even
    /// when a 304 shows that the list has grown past one page.
    async fn get_all<P: DeserializeOwned, T>(
        &self,
        url: &str,
        pace: Pace,
        mut cache: Option<&mut PageCache>,
        items: impl Fn(P) -> Vec<T>,
    ) -> Result<Vec<T>, GitHubError> {
        let mut next = Some(url.to_owned());
        let mut all = Vec::new();
        while let Some(page_url) = next.take() {
            let first = page_url == url;
            let cached = cache
                .as_deref()
                .filter(|_| first)
                .and_then(|cache| cache.pages.get(url));
            let response = self
                .get_response(&page_url, pace, cached.map(|page| page.etag.as_str()))
                .await?;
            let not_modified = response.status() == http::StatusCode::NOT_MODIFIED;
            let body = match cached {
                Some(hit) if not_modified && next_page(&response).is_none() => hit.body.clone(),
                // The cached page is no longer the whole list, so it is fetched again in full.
                Some(_) if not_modified => {
                    if let Some(cache) = cache.as_deref_mut() {
                        cache.pages.remove(url);
                    }
                    next = Some(page_url);
                    continue;
                }
                _ => {
                    next = next_page(&response);
                    let etag = response
                        .headers()
                        .get(http::header::ETAG)
                        .and_then(|etag| etag.to_str().ok())
                        .map(str::to_owned);
                    let body = self.body(&page_url, response).await?;
                    if first && let Some(cache) = cache.as_deref_mut() {
                        match etag.filter(|_| next.is_none()) {
                            Some(etag) => {
                                let entry = CachedPage {
                                    etag,
                                    body: body.clone(),
                                };
                                cache.pages.insert(url.to_owned(), entry);
                            }
                            None => {
                                cache.pages.remove(url);
                            }
                        }
                    }
                    body
                }
            };
            all.extend(items(parse(&page_url, &body)?));
        }
        Ok(all)
    }

    /// Waits until the shared rate-limit backoff, if any, has passed.
    async fn wait_for_backoff(&self) {
        // Another response may move the deadline while this sleeps.
        loop {
            let backoff_until = *self.backoff_until.lock();
            match backoff_until {
                Some(until) if until > Instant::now() => tokio::time::sleep_until(until).await,
                _ => return,
            }
        }
    }

    /// Returns whether a rate-limit backoff is active.
    pub(crate) fn backing_off(&self) -> bool {
        self.backoff_until
            .lock()
            .is_some_and(|until| until > Instant::now())
    }

    /// Returns whether a demand read may send one request more than it needs and still leave
    /// a request above [`RATE_LIMIT_RESERVE`] for the next.
    pub(crate) fn spares_a_demand_request(&self) -> bool {
        let now = unix_seconds(SystemTime::now());
        self.rate_limit.lock().is_none_or(|rate_limit| {
            rate_limit.remaining > RATE_LIMIT_RESERVE + 1 || rate_limit.reset <= now
        })
    }

    /// Returns when demand reads may go on, while the rate limit is down to
    /// [`RATE_LIMIT_RESERVE`] requests: a second after its reset.
    pub(crate) fn demand_resumes_at(&self) -> Option<Instant> {
        let pause = demand_pause(*self.rate_limit.lock(), unix_seconds(SystemTime::now()))?;
        Some(Instant::now() + pause)
    }

    /// Returns the rate limit the latest response reported, for the status, until it resets.
    pub(crate) fn rate_limit_status(&self) -> Option<RateLimitStatus> {
        let rate_limit = (*self.rate_limit.lock())?;
        let now = unix_seconds(SystemTime::now());
        let left = rate_limit.reset.checked_sub(now).filter(|left| *left > 0)?;
        Some(RateLimitStatus {
            limit: rate_limit.limit,
            remaining: rate_limit.remaining,
            resets_at: Instant::now() + Duration::from_secs(left),
            paused: demand_pause(Some(rate_limit), now).is_some(),
        })
    }

    /// Sends a GET request for `url`, with `If-None-Match: etag` when an `ETag` is given.
    ///
    /// A GET that fails before any response is sent again at once, as it changes nothing:
    /// GitHub closes idle connections, and a request on a pooled connection it has just closed
    /// fails with "connection closed before message completed".
    /// Each attempt passes [`GitHub::gate`] first.
    async fn get_response(
        &self,
        url: &str,
        pace: Pace,
        etag: Option<&str>,
    ) -> Result<Response, GitHubError> {
        let headers = etag.and_then(|etag| {
            let etag = http::HeaderValue::from_str(etag).ok()?;
            Some(http::HeaderMap::from_iter([(
                http::header::IF_NONE_MATCH,
                etag,
            )]))
        });
        let mut retried = false;
        loop {
            self.gate(pace).await?;
            match self.client._get_with_headers(url, headers.clone()).await {
                Ok(response) => {
                    self.note_rate_limit(&response);
                    return Ok(response);
                }
                Err(_) if !retried => retried = true,
                Err(err) => return Err(GitHubError::Http(err)),
            }
        }
    }

    /// Sends `request`, a POST or DELETE, at once; the caller waits for a backoff first, if
    /// it should.
    ///
    /// It is never sent twice: a request that failed without a response may still have taken
    /// effect.
    async fn send(
        &self,
        request: impl Future<Output = Result<Response, octocrab::Error>>,
    ) -> Result<Response, GitHubError> {
        let response = request.await.map_err(GitHubError::Http)?;
        self.note_rate_limit(&response);
        Ok(response)
    }

    /// Waits [`POLL_SPACING`] for a polling request, then until any rate-limit backoff has
    /// passed, except for a demand read, which never waits.
    ///
    /// # Errors
    ///
    /// Returns [`GitHubError::DemandBackoff`] for a demand read during a backoff, and
    /// [`GitHubError::RateLimitReserve`] for one while the rate limit is down to its reserve,
    /// so a read that started above it does not spend it.
    async fn gate(&self, pace: Pace) -> Result<(), GitHubError> {
        if pace != Pace::Lifecycle {
            tokio::time::sleep(POLL_SPACING).await;
        }
        if pace != Pace::Demand {
            self.wait_for_backoff().await;
        } else if self.backing_off() {
            return Err(GitHubError::DemandBackoff);
        } else if self.demand_resumes_at().is_some() {
            return Err(GitHubError::RateLimitReserve);
        }
        Ok(())
    }

    /// Keeps the rate limit a response reports, for pausing demand reads.
    fn note_rate_limit(&self, response: &Response) {
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
        };
        if let (Some(remaining), Some(reset)) =
            (header("x-ratelimit-remaining"), header("x-ratelimit-reset"))
        {
            *self.rate_limit.lock() = Some(RateLimit {
                limit: header("x-ratelimit-limit"),
                remaining,
                reset,
            });
        }
    }

    /// Returns the body of a successful response, or the error an unsuccessful one stands for.
    async fn body(&self, path: &str, response: Response) -> Result<bytes::Bytes, GitHubError> {
        if !response.status().is_success() {
            return Err(self.error(path, response).await);
        }
        Ok(response
            .into_body()
            .collect()
            .await
            .map_err(GitHubError::Http)?
            .to_bytes())
    }

    /// Turns an error response into [`GitHubError::RateLimited`], which also delays every
    /// later request, or [`GitHubError::Status`].
    async fn error(&self, path: &str, response: Response) -> GitHubError {
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let limits = RateLimitHeaders {
            retry_after: header("retry-after"),
            remaining: header("x-ratelimit-remaining"),
            reset: header("x-ratelimit-reset"),
        };
        let message = match response.into_body().collect().await {
            Ok(body) => {
                let body = body.to_bytes();
                serde_json::from_slice::<ErrorBody>(&body)
                    .map(|error| error.message)
                    .unwrap_or_else(|_| String::from_utf8_lossy(&body).into_owned())
            }
            Err(err) => err.to_string(),
        };
        if let Some(wait) = rate_limit_wait(status, &limits, &message, SystemTime::now()) {
            let until = Instant::now() + wait;
            let mut backoff_until = self.backoff_until.lock();
            *backoff_until = Some(backoff_until.map_or(until, |current| current.max(until)));
            return GitHubError::RateLimited { wait };
        }
        GitHubError::Status {
            status,
            path: path.to_owned(),
            message,
        }
    }
}

/// Parses a JSON response body.
fn parse<T: DeserializeOwned>(path: &str, body: &[u8]) -> Result<T, GitHubError> {
    serde_json::from_slice(body).map_err(|source| GitHubError::Json {
        path: path.to_owned(),
        source,
    })
}

/// Returns the URL of a list's first page of the largest size, from the list's `path`.
fn first_page_url(path: &str) -> String {
    let separator = if path.contains('?') { '&' } else { '?' };
    format!("{path}{separator}per_page={PER_PAGE}")
}

/// Returns the URL of the page after `response`, if it links one.
fn next_page(response: &Response) -> Option<String> {
    response
        .headers()
        .get("link")
        .and_then(|link| link.to_str().ok())
        .and_then(next_link)
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Returns how long demand reads pause from `now`, in seconds since the Unix epoch, given the
/// latest `rate_limit`: until a second after its reset while no more than
/// [`RATE_LIMIT_RESERVE`] requests are left.
///
/// A rate limit whose reset has passed says nothing any more.
fn demand_pause(rate_limit: Option<RateLimit>, now: u64) -> Option<Duration> {
    let RateLimit {
        remaining, reset, ..
    } = rate_limit?;
    // One more second, as the reset time is rounded down.
    (remaining <= RATE_LIMIT_RESERVE && reset > now).then(|| Duration::from_secs(reset - now + 1))
}

/// Returns the URL of the next page from a `link` header, such as
/// `<https://api.github.com/...&page=2>; rel="next", <...>; rel="last"`.
fn next_link(link: &str) -> Option<String> {
    link.split(',').find_map(|part| {
        let (url, parameters) = part.split_once(';')?;
        parameters
            .split(';')
            .any(|parameter| parameter.trim() == r#"rel="next""#)
            .then(|| {
                url.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_owned()
            })
    })
}

/// The rate-limit headers of an error response.
struct RateLimitHeaders {
    retry_after: Option<String>,
    remaining: Option<String>,
    reset: Option<String>,
}

/// Returns how long to wait before the next request when a 403 or 429 response is a rate
/// limit, following GitHub's guidance: `retry-after` first, then the reset time of an
/// exhausted primary limit, then a minute for a secondary limit, which GitHub names in the
/// message.
fn rate_limit_wait(
    status: u16,
    headers: &RateLimitHeaders,
    message: &str,
    now: SystemTime,
) -> Option<Duration> {
    if status != 403 && status != 429 {
        return None;
    }
    if let Some(seconds) = headers
        .retry_after
        .as_deref()
        .and_then(|value| value.parse().ok())
    {
        return Some(Duration::from_secs(seconds));
    }
    if headers.remaining.as_deref() == Some("0")
        && let Some(reset) = headers
            .reset
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok())
    {
        let now = unix_seconds(now);
        // One more second, as the reset time is rounded down.
        return Some(Duration::from_secs(reset.saturating_sub(now) + 1));
    }
    // Any other 403 is a permission error.
    (status == 429 || message.to_lowercase().contains("secondary rate limit"))
        .then_some(DEFAULT_RATE_LIMIT_WAIT)
}

/// A GitHub API stand-in for tests: an HTTP server on a local port that answers every
/// request with what `respond` returns for it.
#[cfg(test)]
pub(crate) mod test_server {
    use indoc::formatdoc;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    /// A request as the server read it.
    pub(crate) struct Request {
        pub(crate) method: String,
        /// The path with its query.
        pub(crate) path: String,
        pub(crate) if_none_match: Option<String>,
        pub(crate) body: String,
    }

    /// An answer: a status, extra header lines such as `etag: "a"`, and a JSON body, or no
    /// answer at all while `stalled`.
    pub(crate) struct Reply {
        pub(crate) status: u16,
        pub(crate) headers: Vec<String>,
        pub(crate) body: String,
        pub(crate) stalled: bool,
    }

    impl Reply {
        pub(crate) fn json(status: u16, body: &str) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.to_owned(),
                stalled: false,
            }
        }

        /// Takes the request and never answers it, as GitHub does with a request that hangs.
        pub(crate) fn stalled() -> Self {
            Self {
                stalled: true,
                ..Self::json(0, "")
            }
        }
    }

    /// Returns the answer to a request, or `None` to close the connection without one.
    pub(crate) type Respond = Arc<dyn Fn(&Request) -> Option<Reply> + Send + Sync>;

    /// Starts the server and returns its base URL.
    pub(crate) async fn start(respond: Respond) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let respond = Arc::clone(&respond);
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut request_line = String::new();
                    stream.read_line(&mut request_line).await.unwrap();
                    // The rest of the request is read too, as closing a connection with
                    // unread data resets it, which can lose the response.
                    let mut content_length = 0;
                    let mut if_none_match = None;
                    loop {
                        let mut header = String::new();
                        stream.read_line(&mut header).await.unwrap();
                        let header = header.trim_end();
                        if header.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = value.trim().parse().unwrap();
                            } else if name.eq_ignore_ascii_case("if-none-match") {
                                if_none_match = Some(value.trim().to_owned());
                            }
                        }
                    }
                    let mut request_body = vec![0; content_length];
                    stream.read_exact(&mut request_body).await.unwrap();

                    let mut request_line = request_line.split(' ');
                    let request = Request {
                        method: request_line.next().unwrap().to_owned(),
                        path: request_line.next().unwrap().to_owned(),
                        if_none_match,
                        body: String::from_utf8(request_body).unwrap(),
                    };
                    let Some(reply) = respond(&request) else {
                        return;
                    };
                    if reply.stalled {
                        // The connection stays open, unanswered, as long as this task waits.
                        std::future::pending::<()>().await;
                    }
                    let mut response = formatdoc! {"
                        HTTP/1.1 {} X\r
                        content-type: application/json\r
                        content-length: {}\r
                        connection: close\r
                        ",
                        reply.status,
                        reply.body.len()
                    };
                    for header in &reply.headers {
                        response.push_str(header);
                        response.push_str("\r\n");
                    }
                    response.push_str("\r\n");
                    response.push_str(&reply.body);
                    stream.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        format!("http://{address}")
    }
}

#[cfg(test)]
mod tests {
    use super::test_server::{self, Reply, Respond};
    use super::{
        Deletion, GitHub, GitHubError, Pace, PageCache, RateLimit, RateLimitHeaders, RepositoryId,
        demand_pause, next_link, rate_limit_wait,
    };
    use googletest::prelude::*;
    use indoc::indoc;
    use parking_lot::Mutex;
    use serde::Deserialize;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, UNIX_EPOCH};

    /// Demand reads pause only at the reserve, until a second after the reset, and a rate
    /// limit whose reset has passed pauses nothing.
    #[test]
    fn demand_pauses_at_the_reserve_until_the_reset() {
        let now = 1_000;
        let limit = |remaining, reset| {
            Some(RateLimit {
                limit: Some(5000),
                remaining,
                reset,
            })
        };
        assert_eq!(demand_pause(None, now), None);
        assert_eq!(demand_pause(limit(501, 1_100), now), None);
        assert_eq!(
            demand_pause(limit(500, 1_100), now),
            Some(Duration::from_secs(101))
        );
        assert_eq!(demand_pause(limit(0, 1_000), now), None);
    }

    /// At the reserve, a demand read is not sent, while a listing page still is.
    /// GitHub's answer to deleting a runner that runs a job, as it gave it live, means busy.
    #[tokio::test]
    async fn a_runner_running_a_job_is_busy() {
        let respond: Respond = Arc::new(|_| {
            Some(Reply::json(
                422,
                r#"{"message":"Bad request - Runner gh-runner-a is currently running a job and cannot be deleted.","status":"422"}"#,
            ))
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        assert_that!(
            github.delete_runner(RepositoryId(1), 7).await,
            ok(eq(&Deletion::Busy))
        );
    }

    #[tokio::test]
    async fn demand_reads_do_not_spend_the_reserve() {
        let github = GitHub::new("unused".to_owned()).unwrap();
        let reset = super::unix_seconds(std::time::SystemTime::now()) + 600;
        *github.rate_limit.lock() = Some(RateLimit {
            limit: Some(5000),
            remaining: 500,
            reset,
        });
        assert_that!(
            github.gate(Pace::Demand).await,
            err(matches_pattern!(GitHubError::RateLimitReserve))
        );
        // The repository a demand read checks for a runner that waits to register is part of
        // the read.
        assert_that!(
            github.repository(&"o/r".parse().unwrap()).await,
            err(matches_pattern!(GitHubError::RateLimitReserve))
        );
        assert_that!(github.gate(Pace::Discovery).await, ok(anything()));
    }

    /// A response without the hourly limit still paces the demand reads by what is left.
    #[tokio::test]
    async fn the_rate_limit_counts_without_its_hourly_limit() {
        use http_body_util::BodyExt as _;

        let github = GitHub::new("unused".to_owned()).unwrap();
        let body = http_body_util::Empty::new().map_err(|never| match never {});
        let response = http::Response::builder()
            .header("x-ratelimit-remaining", "499")
            .header("x-ratelimit-reset", "2000000000")
            .body(body.boxed())
            .unwrap();
        github.note_rate_limit(&response);
        assert_eq!(
            *github.rate_limit.lock(),
            Some(RateLimit {
                limit: None,
                remaining: 499,
                reset: 2_000_000_000,
            })
        );
    }

    #[derive(Debug, Deserialize)]
    struct Items {
        items: Vec<u64>,
    }

    /// A list that fits on one page is asked for again with its `ETag` and taken from the
    /// cache on 304, while a list of several pages is fetched in full every time and never
    /// cached.
    #[tokio::test]
    async fn only_single_pages_are_revalidated() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let respond: Respond = Arc::new({
            let requests = Arc::clone(&requests);
            move |request| {
                let if_none_match = request.if_none_match.as_deref();
                requests
                    .lock()
                    .push(format!("{} {}", request.path, if_none_match.unwrap_or("-")));
                let (status, headers, body) = match (request.path.as_str(), if_none_match) {
                    ("/single?per_page=100", Some(r#""a""#)) => (304, vec![], ""),
                    ("/single?per_page=100", _) => (200, vec![r#"etag: "a""#], r#"{"items": [1]}"#),
                    ("/paged?per_page=100", _) => (
                        200,
                        vec![
                            r#"etag: "b""#,
                            r#"link: </paged?per_page=100&page=2>; rel="next""#,
                        ],
                        r#"{"items": [1]}"#,
                    ),
                    _ => (200, vec![r#"etag: "c""#], r#"{"items": [2]}"#),
                };
                Some(Reply {
                    status,
                    headers: headers.into_iter().map(str::to_owned).collect(),
                    ..Reply::json(status, body)
                })
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let mut cache = PageCache::default();

        for _ in 0..2 {
            for (url, expected) in [
                ("/single?per_page=100", vec![1]),
                ("/paged?per_page=100", vec![1, 2]),
            ] {
                let items = github
                    .get_all(url, Pace::Lifecycle, Some(&mut cache), |page: Items| {
                        page.items
                    })
                    .await
                    .unwrap();
                assert_eq!(items, expected);
            }
        }

        // The second read of the single page was conditional and answered from the cache.
        assert_that!(
            *requests.lock(),
            elements_are![
                eq("/single?per_page=100 -"),
                eq("/paged?per_page=100 -"),
                eq("/paged?per_page=100&page=2 -"),
                eq(r#"/single?per_page=100 "a""#),
                eq("/paged?per_page=100 -"),
                eq("/paged?per_page=100&page=2 -"),
            ]
        );
        assert_that!(
            cache.pages.keys().collect::<Vec<_>>(),
            elements_are![eq(&"/single?per_page=100")]
        );
    }

    /// A cached page whose 304 links a next page is no longer the whole list, so the list is
    /// fetched again in full and leaves the cache.
    #[tokio::test]
    async fn a_list_grown_past_one_page_is_fetched_again() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let respond: Respond = Arc::new({
            let requests = Arc::clone(&requests);
            move |request| {
                let mut requests = requests.lock();
                requests.push(format!(
                    "{} {}",
                    request.path,
                    request.if_none_match.as_deref().unwrap_or("-")
                ));
                let next = r#"link: </grown?per_page=100&page=2>; rel="next""#;
                let (status, headers, body) = match request.path.as_str() {
                    "/grown?per_page=100&page=2" => (200, vec![], r#"{"items": [2]}"#),
                    _ if request.if_none_match.is_some() => (304, vec![next], ""),
                    _ if requests.len() == 1 => (200, vec![r#"etag: "g""#], r#"{"items": [1]}"#),
                    _ => (200, vec![next], r#"{"items": [1]}"#),
                };
                Some(Reply {
                    status,
                    headers: headers.into_iter().map(str::to_owned).collect(),
                    ..Reply::json(status, body)
                })
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let mut cache = PageCache::default();
        let url = "/grown?per_page=100";

        let mut reads = Vec::new();
        for _ in 0..2 {
            let items = github
                .get_all(url, Pace::Lifecycle, Some(&mut cache), |page: Items| {
                    page.items
                })
                .await
                .unwrap();
            reads.push(items);
        }

        assert_eq!(reads, [vec![1], vec![1, 2]]);
        assert_that!(
            *requests.lock(),
            elements_are![
                eq("/grown?per_page=100 -"),
                eq(r#"/grown?per_page=100 "g""#),
                eq("/grown?per_page=100 -"),
                eq("/grown?per_page=100&page=2 -"),
            ]
        );
        assert_that!(cache.pages, is_empty());
    }

    /// A GET whose connection closes before any answer is sent once more, while a POST is
    /// never sent twice.
    #[tokio::test]
    async fn only_gets_are_retried_after_a_closed_connection() {
        let gets = Arc::new(AtomicUsize::new(0));
        let posts = Arc::new(AtomicUsize::new(0));
        let respond: Respond = Arc::new({
            let gets = Arc::clone(&gets);
            let posts = Arc::clone(&posts);
            move |request| {
                if request.method == "POST" {
                    posts.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                if gets.fetch_add(1, Ordering::Relaxed) == 0 {
                    return None;
                }
                Some(Reply::json(
                    200,
                    r#"{"id": 1, "full_name": "o/r", "visibility": "private", "permissions": {"admin": true}}"#,
                ))
            }
        });
        let api = test_server::start(respond).await;
        let github = GitHub::with_api(&api, "token".to_owned()).unwrap();
        let repository = "o/r".parse().unwrap();

        let listed = github.repository(&repository).await.unwrap();
        assert!(listed.is_eligible_for(None));
        assert_eq!(gets.load(Ordering::Relaxed), 2);

        let label = crate::config::Config::parse(
            indoc! {r#"
                [[runners]]
                repositories = ["o/r"]
                provider = "incus"
                image = "i"
                cpus = 2
                memory = "2GiB"
            "#},
            &crate::config::HostResources {
                cpus: std::num::NonZeroU32::new(4).unwrap(),
                memory: "8GiB".parse().unwrap(),
                tart_home: None,
            },
        )
        .unwrap()
        .runners[0]
            .label
            .clone();
        assert!(
            github
                .generate_jit_config(&repository, "gh-runner-a", &label, "_work")
                .await
                .is_err()
        );
        assert_eq!(posts.load(Ordering::Relaxed), 1);
    }

    fn headers(
        retry_after: Option<&str>,
        remaining: Option<&str>,
        reset: Option<&str>,
    ) -> RateLimitHeaders {
        RateLimitHeaders {
            retry_after: retry_after.map(str::to_owned),
            remaining: remaining.map(str::to_owned),
            reset: reset.map(str::to_owned),
        }
    }

    #[test]
    fn rate_limits_follow_github_headers() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);

        // Retry-After wins, on 403 and 429 alike.
        assert_eq!(
            rate_limit_wait(403, &headers(Some("30"), Some("0"), Some("2000")), "", now),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            rate_limit_wait(429, &headers(Some("5"), None, None), "", now),
            Some(Duration::from_secs(5))
        );

        // An exhausted primary limit waits until its reset.
        assert_eq!(
            rate_limit_wait(403, &headers(None, Some("0"), Some("1100")), "", now),
            Some(Duration::from_secs(101))
        );

        // A 429 without headers waits a minute.
        assert_eq!(
            rate_limit_wait(429, &headers(None, None, None), "", now),
            Some(Duration::from_secs(60))
        );

        // A secondary limit names itself only in the message.
        assert_eq!(
            rate_limit_wait(
                403,
                &headers(None, Some("4999"), Some("1100")),
                "You have exceeded a secondary rate limit. Please wait a few minutes before you try again.",
                now
            ),
            Some(Duration::from_secs(60))
        );

        // A 403 with requests left is a permission error, and other statuses are no limit.
        assert_eq!(
            rate_limit_wait(403, &headers(None, Some("4999"), Some("1100")), "", now),
            None
        );
        assert_eq!(
            rate_limit_wait(404, &headers(Some("30"), None, None), "", now),
            None
        );
    }

    #[test]
    fn next_link_follows_rel_next() {
        let link = "<https://api.github.com/repositories/1/actions/runs?per_page=100&page=2>; rel=\"next\", \
                    <https://api.github.com/repositories/1/actions/runs?per_page=100&page=5>; rel=\"last\"";
        assert_eq!(
            next_link(link).as_deref(),
            Some("https://api.github.com/repositories/1/actions/runs?per_page=100&page=2")
        );

        // The last page links back only.
        let last = r#"<https://api.github.com/x?page=1>; rel="first", <https://api.github.com/x?page=4>; rel="prev""#;
        assert_eq!(next_link(last), None);
    }
}
