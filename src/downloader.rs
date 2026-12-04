mod archive;
mod ffmpeg;

use std::{
    collections::{HashSet, hash_map::RandomState},
    ffi::OsString,
    hash::BuildHasher,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::{
    Response, StatusCode,
    header::{
        ACCEPT, ACCEPT_RANGES, CONTENT_RANGE, COOKIE, ETAG, HeaderMap, HeaderName, HeaderValue,
        IF_RANGE, LAST_MODIFIED, LOCATION, RANGE, REFERER, RETRY_AFTER, USER_AGENT,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::{
    fs::{self, OpenOptions},
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Semaphore,
    time::sleep,
};
use url::{Host, Url};

use crate::{
    build_proxy,
    credentials::CredentialStore,
    domain::{
        ArchiveEntry, ArtifactRecord, DownloadEvent, DownloadEventKind, DownloadPlan,
        DownloadSource, DownloadSummary, DownloadTask, FailureRecord, MuxFormat, MuxTrack,
        MuxTrackKind, SkipInfo, SkippedRecord,
    },
    errors::{AppError, Result},
    private_fs, runtime_config,
};

const DEFAULT_RETRIES: usize = 3;
const PROGRESS_INTERVAL_BYTES: u64 = 512 * 1024;
const RESUME_METADATA_VERSION: u32 = 2;
const MIN_CHUNK_SIZE: u64 = 4 * 1024;
const MAX_CHUNKS: usize = 10_000;
const MAX_GLOBAL_HTTP_TRANSFERS: usize = 64;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

pub trait EventSink: Send + Sync {
    fn emit(&self, event: &DownloadEvent);
}

impl<F> EventSink for F
where
    F: Fn(&DownloadEvent) + Send + Sync,
{
    fn emit(&self, event: &DownloadEvent) {
        self(event);
    }
}

#[derive(Default)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn emit(&self, _event: &DownloadEvent) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollisionPolicy {
    Skip,
    Overwrite,
    Rename,
}

#[derive(Debug, Clone)]
pub struct ExecuteOptions {
    pub output_root: PathBuf,
    pub collision: CollisionPolicy,
    pub proxy: Option<String>,
    pub ffmpeg: PathBuf,
    pub timeout: Duration,
    pub item_concurrency: usize,
    pub chunk_concurrency: usize,
    pub multipart_threshold: u64,
    pub chunk_size: u64,
    pub cookies_path: Option<PathBuf>,
    pub config_dir: PathBuf,
    pub dedupe: bool,
}

impl Default for ExecuteOptions {
    fn default() -> Self {
        Self {
            output_root: PathBuf::from("./downloads"),
            collision: CollisionPolicy::Skip,
            proxy: None,
            ffmpeg: PathBuf::from("ffmpeg"),
            timeout: Duration::from_secs(30),
            item_concurrency: 4,
            chunk_concurrency: 4,
            multipart_threshold: 32 * 1024 * 1024,
            chunk_size: 8 * 1024 * 1024,
            cookies_path: None,
            config_dir: crate::credentials::default_config_dir(),
            dedupe: false,
        }
    }
}

pub async fn execute_plan(
    plan: DownloadPlan,
    options: ExecuteOptions,
    sink: Arc<dyn EventSink>,
) -> Result<DownloadSummary> {
    plan.validate()?;
    let executor = DownloadExecutor::new(options, sink)?;
    executor.run(plan).await
}

struct DownloadExecutor {
    options: ExecuteOptions,
    client: reqwest::Client,
    credentials: CredentialStore,
    sink: Arc<dyn EventSink>,
    seen_hashes: Arc<Mutex<HashSet<[u8; 32]>>>,
    reserved_targets: Arc<Mutex<HashSet<String>>>,
    http_permits: Arc<Semaphore>,
}

impl DownloadExecutor {
    fn new(options: ExecuteOptions, sink: Arc<dyn EventSink>) -> Result<Self> {
        if options.item_concurrency == 0
            || options.item_concurrency > runtime_config::MAX_CONCURRENCY
            || options.chunk_concurrency == 0
            || options.chunk_concurrency > runtime_config::MAX_CHUNK_CONCURRENCY
            || options.chunk_size < MIN_CHUNK_SIZE
            || options.ffmpeg.as_os_str().is_empty()
        {
            return Err(AppError::new(
                "config.invalid",
                format!(
                    "concurrency (1..={}), chunkConcurrency (1..={}), chunkSize (>= {MIN_CHUNK_SIZE}) and ffmpeg must be configured",
                    runtime_config::MAX_CONCURRENCY,
                    runtime_config::MAX_CHUNK_CONCURRENCY,
                ),
                false,
            ));
        }
        let mut builder = reqwest::Client::builder()
            .connect_timeout(options.timeout)
            .read_timeout(options.timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(proxy) = options
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            builder = builder.proxy(build_proxy(proxy)?);
        }
        let client = builder
            .build()
            .map_err(|error| AppError::http_request(&error))?;
        let credentials =
            CredentialStore::new(options.config_dir.clone(), options.cookies_path.clone());
        let max_transfers = options
            .item_concurrency
            .saturating_mul(options.chunk_concurrency)
            .clamp(1, MAX_GLOBAL_HTTP_TRANSFERS);
        Ok(Self {
            options,
            client,
            credentials,
            sink,
            seen_hashes: Arc::new(Mutex::new(HashSet::new())),
            reserved_targets: Arc::new(Mutex::new(HashSet::new())),
            http_permits: Arc::new(Semaphore::new(max_transfers)),
        })
    }

    async fn run(&self, plan: DownloadPlan) -> Result<DownloadSummary> {
        fs::create_dir_all(&self.options.output_root)
            .await
            .map_err(|error| {
                AppError::filesystem("create output directory", &self.options.output_root, &error)
            })?;
        let output_root = fs::canonicalize(&self.options.output_root)
            .await
            .map_err(|error| {
                AppError::filesystem(
                    "resolve output directory",
                    &self.options.output_root,
                    &error,
                )
            })?;

        // Pre-hash existing file targets before spawning concurrent downloads so --dedupe
        // deterministically deduplicates against pre-existing outputs.
        if self.options.dedupe && self.options.collision == CollisionPolicy::Skip {
            for task in &plan.tasks {
                if let DownloadTask::File { output, .. } = task {
                    let target = join_portable_path(&output_root, &output.relative_path);
                    if let Ok(meta) = fs::symlink_metadata(&target).await
                        && !meta.file_type().is_symlink()
                        && meta.is_file()
                        && let Ok(digest) = sha256_file(&target).await
                        && let Ok(mut seen) = self.seen_hashes.lock()
                    {
                        seen.insert(digest);
                    }
                }
            }
        }

        let futures = plan.tasks.into_iter().enumerate().map(|(index, task)| {
            let output_root = output_root.clone();
            async move { (index, self.process_task(task, &output_root).await) }
        });
        let mut outcomes: Vec<(usize, TaskOutcome)> = stream::iter(futures)
            .buffer_unordered(self.options.item_concurrency)
            .collect()
            .await;
        outcomes.sort_by_key(|(index, _)| *index);

        let mut summary = DownloadSummary::empty();
        for (_, outcome) in outcomes {
            summary.artifacts.extend(outcome.artifacts);
            summary.failures.extend(outcome.failures);
            summary.skipped.extend(outcome.skipped);
        }
        summary.success = summary.failures.is_empty();
        self.emit(DownloadEvent::done(&summary));
        Ok(summary)
    }

    async fn process_task(&self, task: DownloadTask, output_root: &Path) -> TaskOutcome {
        match task {
            DownloadTask::File {
                id,
                sources,
                output,
            } => {
                self.process_file_task(id, sources, output.relative_path, output_root)
                    .await
            }
            DownloadTask::Archive {
                id,
                entries,
                output,
            } => {
                self.process_archive_task(id, entries, output.relative_path, output_root)
                    .await
            }
            DownloadTask::Mux {
                id,
                tracks,
                format,
                output,
            } => {
                self.process_mux_task(id, tracks, format, output.relative_path, output_root)
                    .await
            }
        }
    }

    async fn process_file_task(
        &self,
        id: String,
        sources: Vec<DownloadSource>,
        relative_path: String,
        output_root: &Path,
    ) -> TaskOutcome {
        self.emit(DownloadEvent::new(DownloadEventKind::Start {
            task_id: id.clone(),
            output: relative_path.clone(),
        }));
        let mut outcome = TaskOutcome::default();
        match self
            .process_file(
                &id,
                &sources,
                &relative_path,
                output_root,
                self.options.collision,
                self.options.dedupe,
            )
            .await
        {
            Ok(FileOutcome::Artifact { record, .. }) => self.record_artifact(&mut outcome, record),
            Ok(FileOutcome::Skipped { record, .. }) => self.record_skipped(&mut outcome, record),
            Err(error) => self.record_failure(&mut outcome, id, error),
        }
        outcome
    }

    async fn process_archive_task(
        &self,
        id: String,
        entries: Vec<ArchiveEntry>,
        relative_path: String,
        output_root: &Path,
    ) -> TaskOutcome {
        self.emit(DownloadEvent::new(DownloadEventKind::Start {
            task_id: id.clone(),
            output: relative_path.clone(),
        }));
        let mut outcome = TaskOutcome::default();
        if let Err(error) = self
            .process_archive(&id, entries, &relative_path, output_root, &mut outcome)
            .await
        {
            self.record_failure(&mut outcome, id, error);
        }
        outcome
    }

    async fn process_archive(
        &self,
        task_id: &str,
        entries: Vec<ArchiveEntry>,
        relative_path: &str,
        output_root: &Path,
        outcome: &mut TaskOutcome,
    ) -> Result<()> {
        let logical_fp = archive_logical_fingerprint(task_id, relative_path, &entries)?;
        let prepared = self
            .prepare_target(output_root, relative_path, self.options.collision)
            .await?;
        let target = match prepared {
            PreparedTarget::Ready(path) => path,
            PreparedTarget::Skipped(path) => {
                let sidecar_path = append_suffix(&path, ".easydl.json");
                match archive::inspect_partial_state(&sidecar_path, task_id, &logical_fp).await? {
                    archive::PartialArchiveState::Matching => path,
                    archive::PartialArchiveState::StalePartial => {
                        // A partial sidecar marks the existing archive as incomplete; never
                        // treat it as completed under Skip. Clear stale partial state and rebuild.
                        let _ = remove_download_temp_state(&path).await;
                        path
                    }
                    archive::PartialArchiveState::None => {
                        self.record_skipped(
                            outcome,
                            SkippedRecord {
                                task_id: task_id.to_owned(),
                                path: path.to_string_lossy().to_string(),
                                reason: SkipInfo {
                                    code: "filesystem.exists".to_owned(),
                                    message: "file already exists".to_owned(),
                                },
                            },
                        );
                        return Ok(());
                    }
                }
            }
        };

        let parts_dir = append_suffix(&target, ".parts");
        let sidecar_path = append_suffix(&target, ".easydl.json");
        ensure_parts_directory(&parts_dir).await?;
        let parts_root = fs::canonicalize(&parts_dir)
            .await
            .map_err(|error| AppError::filesystem("resolve archive state", &parts_dir, &error))?;

        let futures = entries.into_iter().enumerate().map(|(index, entry)| {
            let parts_root = parts_root.clone();
            let entry_task_id = archive_entry_task_id(task_id, &entry.id);
            let entry_key = fingerprint(&(task_id, &entry.id, &entry.path))
                .unwrap_or_else(|_| logical_fp.clone());
            let staging_path =
                format!("entry_{index:05}_{}", &entry_key[..16.min(entry_key.len())]);
            async move {
                let result = Box::pin(self.process_file(
                    &entry_task_id,
                    &entry.sources,
                    &staging_path,
                    &parts_root,
                    CollisionPolicy::Skip,
                    false,
                ))
                .await;
                (index, entry, entry_task_id, result)
            }
        });
        let mut entry_outcomes: Vec<(usize, ArchiveEntry, String, Result<FileOutcome>)> =
            stream::iter(futures)
                .buffer_unordered(self.options.item_concurrency)
                .collect()
                .await;
        entry_outcomes.sort_by_key(|(index, _, _, _)| *index);

        let mut files = Vec::new();
        let mut failed_entries = Vec::new();
        let mut archive_hashes = HashSet::<[u8; 32]>::new();
        for (_, entry, entry_task_id, result) in entry_outcomes {
            match result {
                Ok(FileOutcome::Artifact {
                    path: entry_path, ..
                })
                | Ok(FileOutcome::Skipped {
                    path: entry_path, ..
                }) => {
                    if self.options.dedupe {
                        let digest = sha256_file(&entry_path).await?;
                        if !archive_hashes.insert(digest) {
                            self.record_skipped(
                                outcome,
                                SkippedRecord {
                                    task_id: entry_task_id,
                                    path: entry.path,
                                    reason: SkipInfo {
                                        code: "download.duplicate_content".to_owned(),
                                        message: "duplicate content skipped (sha256)".to_owned(),
                                    },
                                },
                            );
                            continue;
                        }
                    }
                    files.push(archive::ArchiveFile {
                        name: entry.path,
                        path: entry_path,
                    });
                }
                Err(error) => {
                    failed_entries.push(entry.id.clone());
                    self.record_failure(
                        outcome,
                        entry_task_id,
                        error
                            .with_context("archiveTaskId", task_id)
                            .with_context("entryId", entry.id)
                            .with_context("entryPath", entry.path),
                    );
                }
            }
        }

        if files.is_empty() {
            let _ = remove_dir_if_exists(&parts_dir).await;
            return Ok(());
        }

        let partial = !failed_entries.is_empty();
        if partial {
            archive::mark_partial(&sidecar_path, task_id, &logical_fp, failed_entries).await?;
        }
        archive::write_zip_archive(&target, files).await?;
        if !partial {
            // The final archive is already published; cleanup failures are best-effort.
            let _ = remove_file_if_exists(&sidecar_path).await;
            let _ = remove_dir_if_exists(&parts_dir).await;
        }
        self.record_artifact(
            outcome,
            ArtifactRecord {
                task_id: task_id.to_owned(),
                path: target.to_string_lossy().to_string(),
                partial,
            },
        );
        Ok(())
    }

    async fn process_mux_task(
        &self,
        id: String,
        tracks: Vec<MuxTrack>,
        format: MuxFormat,
        relative_path: String,
        output_root: &Path,
    ) -> TaskOutcome {
        self.emit(DownloadEvent::new(DownloadEventKind::Start {
            task_id: id.clone(),
            output: relative_path.clone(),
        }));
        let mut outcome = TaskOutcome::default();
        if let Err(error) = self
            .process_mux(
                &id,
                tracks,
                format,
                &relative_path,
                output_root,
                &mut outcome,
            )
            .await
        {
            self.record_failure(&mut outcome, id, error);
        }
        outcome
    }

    async fn process_mux(
        &self,
        task_id: &str,
        tracks: Vec<MuxTrack>,
        format: MuxFormat,
        relative_path: &str,
        output_root: &Path,
        outcome: &mut TaskOutcome,
    ) -> Result<()> {
        let prepared = self
            .prepare_target(output_root, relative_path, self.options.collision)
            .await?;
        let target = match prepared {
            PreparedTarget::Ready(path) => path,
            PreparedTarget::Skipped(path) => {
                self.record_skipped(
                    outcome,
                    SkippedRecord {
                        task_id: task_id.to_owned(),
                        path: path.to_string_lossy().to_string(),
                        reason: SkipInfo {
                            code: "filesystem.exists".to_owned(),
                            message: "file already exists".to_owned(),
                        },
                    },
                );
                return Ok(());
            }
        };

        ffmpeg::ensure_available(&self.options.ffmpeg).await?;

        let parts_dir = append_suffix(&target, ".parts");
        ensure_parts_directory(&parts_dir).await?;
        let parts_root = fs::canonicalize(&parts_dir)
            .await
            .map_err(|error| AppError::filesystem("resolve mux state", &parts_dir, &error))?;

        let futures = tracks.into_iter().enumerate().map(|(index, track)| {
            let parts_root = parts_root.clone();
            let track_task_id = mux_track_task_id(task_id, &track.id);
            let track_key = fingerprint(&(task_id, relative_path, format, &track.id, track.kind))
                .unwrap_or_else(|_| track.id.clone());
            let staging_path =
                format!("track_{index:05}_{}", &track_key[..16.min(track_key.len())]);
            async move {
                let result = Box::pin(self.process_file(
                    &track_task_id,
                    &track.sources,
                    &staging_path,
                    &parts_root,
                    CollisionPolicy::Skip,
                    false,
                ))
                .await;
                (index, track, track_task_id, result)
            }
        });
        let mut track_outcomes: Vec<(usize, MuxTrack, String, Result<FileOutcome>)> =
            stream::iter(futures)
                .buffer_unordered(self.options.item_concurrency)
                .collect()
                .await;
        track_outcomes.sort_by_key(|(index, _, _, _)| *index);

        let mut inputs = Vec::new();
        let mut failed = false;
        for (_, track, track_task_id, result) in track_outcomes {
            match result {
                Ok(FileOutcome::Artifact { path, .. }) | Ok(FileOutcome::Skipped { path, .. }) => {
                    inputs.push(ffmpeg::MuxInput {
                        kind: track.kind,
                        path,
                    });
                }
                Err(error) => {
                    failed = true;
                    self.record_failure(
                        outcome,
                        track_task_id,
                        error
                            .with_context("muxTaskId", task_id)
                            .with_context("trackId", track.id)
                            .with_context(
                                "trackKind",
                                match track.kind {
                                    MuxTrackKind::Video => "video",
                                    MuxTrackKind::Audio => "audio",
                                },
                            ),
                    );
                }
            }
        }
        if failed {
            return Ok(());
        }

        let mux_timeout = self
            .options
            .timeout
            .saturating_mul(20)
            .max(ffmpeg::DEFAULT_MUX_TIMEOUT);
        ffmpeg::mux(&self.options.ffmpeg, format, &target, inputs, mux_timeout).await?;
        // Final muxed file is already atomically published; cleanup is best-effort.
        let _ = remove_dir_if_exists(&parts_dir).await;
        self.record_artifact(
            outcome,
            ArtifactRecord {
                task_id: task_id.to_owned(),
                path: target.to_string_lossy().to_string(),
                partial: false,
            },
        );
        Ok(())
    }

    fn record_artifact(&self, outcome: &mut TaskOutcome, artifact: ArtifactRecord) {
        self.emit(DownloadEvent::new(DownloadEventKind::Artifact {
            task_id: artifact.task_id.clone(),
            path: artifact.path.clone(),
            partial: artifact.partial,
        }));
        outcome.artifacts.push(artifact);
    }

    fn record_skipped(&self, outcome: &mut TaskOutcome, skipped: SkippedRecord) {
        self.emit(DownloadEvent::new(DownloadEventKind::Skipped {
            task_id: skipped.task_id.clone(),
            path: skipped.path.clone(),
            reason: skipped.reason.clone(),
        }));
        outcome.skipped.push(skipped);
    }

    fn record_failure(&self, outcome: &mut TaskOutcome, task_id: String, error: AppError) {
        let failure = FailureRecord {
            task_id,
            error: error.info,
        };
        self.emit(DownloadEvent::new(DownloadEventKind::Error {
            task_id: failure.task_id.clone(),
            error: failure.error.clone(),
        }));
        outcome.failures.push(failure);
    }

    async fn process_file(
        &self,
        task_id: &str,
        sources: &[DownloadSource],
        relative_path: &str,
        output_root: &Path,
        collision: CollisionPolicy,
        dedupe_file: bool,
    ) -> Result<FileOutcome> {
        let prepared = self
            .prepare_target(output_root, relative_path, collision)
            .await?;
        let target = match prepared {
            PreparedTarget::Ready(path) => path,
            PreparedTarget::Skipped(path) => {
                if dedupe_file
                    && let Ok(digest) = sha256_file(&path).await
                    && let Ok(mut seen) = self.seen_hashes.lock()
                {
                    seen.insert(digest);
                }
                return Ok(FileOutcome::Skipped {
                    record: SkippedRecord {
                        task_id: task_id.to_owned(),
                        path: path.to_string_lossy().to_string(),
                        reason: SkipInfo {
                            code: "filesystem.exists".to_owned(),
                            message: "file already exists".to_owned(),
                        },
                    },
                    path,
                });
            }
        };

        let part_path = append_suffix(&target, ".part");
        let parts_dir = append_suffix(&target, ".parts");
        let concat_path = append_suffix(&part_path, ".concat");
        let sidecar_path = append_suffix(&target, ".easydl.json");
        let mut last_error: Option<AppError> = None;

        for (source_index, source) in sources.iter().enumerate() {
            if source_index > 0 {
                self.reset_partial_state(
                    task_id,
                    &part_path,
                    &parts_dir,
                    &concat_path,
                    &sidecar_path,
                    "download.source_changed",
                    "switching to a fallback download source",
                )
                .await?;
            }

            let fingerprint = source_fingerprint(task_id, relative_path, source)?;
            let logical_key = logical_source_key(task_id, relative_path, source)?;
            let mut fatal_local_error = false;
            for attempt in 1..=DEFAULT_RETRIES {
                match self
                    .download_source(
                        task_id,
                        source,
                        &fingerprint,
                        &logical_key,
                        &part_path,
                        &parts_dir,
                        &concat_path,
                        &sidecar_path,
                    )
                    .await
                {
                    Ok(()) => {
                        let mut inserted_digest = None;
                        if dedupe_file {
                            let digest = sha256_file(&part_path).await?;
                            let is_unique = self
                                .seen_hashes
                                .lock()
                                .map(|mut seen| seen.insert(digest))
                                .unwrap_or(true);
                            if !is_unique {
                                let _ = remove_file_if_exists(&part_path).await;
                                let _ = remove_file_if_exists(&sidecar_path).await;
                                let _ = remove_file_if_exists(&concat_path).await;
                                let _ = remove_dir_if_exists(&parts_dir).await;
                                return Ok(FileOutcome::Skipped {
                                    record: SkippedRecord {
                                        task_id: task_id.to_owned(),
                                        path: target.to_string_lossy().to_string(),
                                        reason: SkipInfo {
                                            code: "download.duplicate_content".to_owned(),
                                            message: "duplicate content skipped (sha256)"
                                                .to_owned(),
                                        },
                                    },
                                    path: target,
                                });
                            }
                            inserted_digest = Some(digest);
                        }
                        if let Err(error) = publish_file(&part_path, &target, collision).await {
                            if let Some(digest) = inserted_digest
                                && let Ok(mut seen) = self.seen_hashes.lock()
                            {
                                seen.remove(&digest);
                            }
                            return Err(error);
                        }
                        // Stale internal state is harmless once the completed target exists. Do
                        // not turn a completed artifact into a failure solely because cleanup failed.
                        let _ = remove_file_if_exists(&sidecar_path).await;
                        let _ = remove_file_if_exists(&concat_path).await;
                        let _ = remove_dir_if_exists(&parts_dir).await;
                        return Ok(FileOutcome::Artifact {
                            record: ArtifactRecord {
                                task_id: task_id.to_owned(),
                                path: target.to_string_lossy().to_string(),
                                partial: false,
                            },
                            path: target,
                        });
                    }
                    Err(error) => {
                        if error.info.code.starts_with("filesystem.")
                            || error.info.code.starts_with("output.")
                        {
                            last_error = Some(error);
                            fatal_local_error = true;
                            break;
                        }
                        let retry = error.info.retryable && attempt < DEFAULT_RETRIES;
                        let delay = retry_backoff_delay(attempt, &error);
                        last_error = Some(error);
                        if retry {
                            sleep(delay).await;
                        } else {
                            break;
                        }
                    }
                }
            }
            if fatal_local_error {
                break;
            }
        }

        let last = last_error.unwrap_or_else(|| {
            AppError::new(
                "download.no_sources",
                "file task has no usable download source",
                false,
            )
        });
        if last.info.code.starts_with("auth.") {
            return Err(last.with_context("sourcesTried", sources.len()));
        }
        if last.info.code.starts_with("filesystem.") || last.info.code.starts_with("output.") {
            return Err(last);
        }
        Err(AppError::new(
            "download.sources_exhausted",
            format!("all download sources failed: {}", last.info.message),
            last.info.retryable,
        )
        .with_context("lastCode", last.info.code))
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_source(
        &self,
        task_id: &str,
        source: &DownloadSource,
        fingerprint: &str,
        logical_key: &str,
        part_path: &Path,
        parts_dir: &Path,
        concat_path: &Path,
        sidecar_path: &Path,
    ) -> Result<()> {
        let part_size = inspect_partial_file(part_path).await?;
        let parts_present = inspect_parts_directory(parts_dir).await?;
        let concat_present = path_exists(concat_path).await?;
        let has_transfer_state = part_size > 0 || parts_present || concat_present;
        if !has_transfer_state {
            remove_file_if_exists(part_path).await?;
            remove_file_if_exists(concat_path).await?;
            remove_dir_if_exists(parts_dir).await?;
            remove_file_if_exists(sidecar_path).await?;
            return self
                .start_new_transfer(
                    task_id,
                    source,
                    fingerprint,
                    logical_key,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    None,
                )
                .await;
        }

        let metadata = match load_resume_metadata(sidecar_path).await? {
            ResumeMetadataState::Valid(metadata) => metadata,
            ResumeMetadataState::Missing => {
                self.reset_partial_state(
                    task_id,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    "resume.metadata_missing",
                    "partial download has no identity metadata; restarting safely",
                )
                .await?;
                return self
                    .start_new_transfer(
                        task_id,
                        source,
                        fingerprint,
                        logical_key,
                        part_path,
                        parts_dir,
                        concat_path,
                        sidecar_path,
                        None,
                    )
                    .await;
            }
            ResumeMetadataState::Invalid => {
                self.reset_partial_state(
                    task_id,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    "resume.metadata_invalid",
                    "partial download metadata is invalid; restarting safely",
                )
                .await?;
                return self
                    .start_new_transfer(
                        task_id,
                        source,
                        fingerprint,
                        logical_key,
                        part_path,
                        parts_dir,
                        concat_path,
                        sidecar_path,
                        None,
                    )
                    .await;
            }
        };

        // Preserve existing partial data if probing fails due to transient network/5xx/429
        // or auth errors; only reset when the server responds with an incompatible identity.
        let remote = self.probe_source(source).await?;

        if let Err(reason) = validate_resume_identity(
            &metadata,
            task_id,
            fingerprint,
            logical_key,
            &source.url,
            &remote,
            part_size,
        ) {
            self.reset_partial_state(
                task_id,
                part_path,
                parts_dir,
                concat_path,
                sidecar_path,
                &reason.code,
                &reason.message,
            )
            .await?;
            return self
                .start_new_transfer(
                    task_id,
                    source,
                    fingerprint,
                    logical_key,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    Some(remote),
                )
                .await;
        }

        let total = remote.total.expect("validated resume identity has a total");
        match metadata.layout {
            ResumeLayout::Sequential => {
                if parts_present || concat_present || part_size == 0 {
                    self.reset_partial_state(
                        task_id,
                        part_path,
                        parts_dir,
                        concat_path,
                        sidecar_path,
                        "resume.layout_mismatch",
                        "partial download state does not match its sequential layout",
                    )
                    .await?;
                    return self
                        .start_new_transfer(
                            task_id,
                            source,
                            fingerprint,
                            logical_key,
                            part_path,
                            parts_dir,
                            concat_path,
                            sidecar_path,
                            Some(remote),
                        )
                        .await;
                }
                if part_size == total {
                    self.emit(DownloadEvent::new(DownloadEventKind::Progress {
                        task_id: task_id.to_owned(),
                        downloaded: total,
                        total: Some(total),
                    }));
                    return Ok(());
                }
                if !remote.supports_ranges {
                    self.reset_partial_state(
                        task_id,
                        part_path,
                        parts_dir,
                        concat_path,
                        sidecar_path,
                        "resume.range_unsupported",
                        "remote server no longer supports range requests; restarting safely",
                    )
                    .await?;
                    return self
                        .download_fresh(
                            task_id,
                            source,
                            fingerprint,
                            logical_key,
                            part_path,
                            sidecar_path,
                        )
                        .await;
                }
                Box::pin(self.download_resumed(
                    task_id,
                    source,
                    fingerprint,
                    logical_key,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    part_size,
                    remote,
                ))
                .await
            }
            ResumeLayout::Multipart { chunk_size } => {
                if part_size > 0 {
                    if part_size == total {
                        let _ = remove_file_if_exists(concat_path).await;
                        let _ = remove_dir_if_exists(parts_dir).await;
                        self.emit(DownloadEvent::new(DownloadEventKind::Progress {
                            task_id: task_id.to_owned(),
                            downloaded: total,
                            total: Some(total),
                        }));
                        return Ok(());
                    }
                    self.reset_partial_state(
                        task_id,
                        part_path,
                        parts_dir,
                        concat_path,
                        sidecar_path,
                        "resume.layout_mismatch",
                        "multipart state contains an incomplete final part; restarting safely",
                    )
                    .await?;
                    return self
                        .start_new_transfer(
                            task_id,
                            source,
                            fingerprint,
                            logical_key,
                            part_path,
                            parts_dir,
                            concat_path,
                            sidecar_path,
                            Some(remote),
                        )
                        .await;
                }
                if !parts_present
                    || chunk_size < MIN_CHUNK_SIZE
                    || total.div_ceil(chunk_size) > MAX_CHUNKS as u64
                {
                    self.reset_partial_state(
                        task_id,
                        part_path,
                        parts_dir,
                        concat_path,
                        sidecar_path,
                        "resume.layout_mismatch",
                        "multipart download state is incomplete or invalid; restarting safely",
                    )
                    .await?;
                    return self
                        .start_new_transfer(
                            task_id,
                            source,
                            fingerprint,
                            logical_key,
                            part_path,
                            parts_dir,
                            concat_path,
                            sidecar_path,
                            Some(remote),
                        )
                        .await;
                }
                if !remote.supports_ranges {
                    self.reset_partial_state(
                        task_id,
                        part_path,
                        parts_dir,
                        concat_path,
                        sidecar_path,
                        "resume.range_unsupported",
                        "remote server no longer supports multipart ranges; restarting sequentially",
                    )
                    .await?;
                    return self
                        .download_fresh(
                            task_id,
                            source,
                            fingerprint,
                            logical_key,
                            part_path,
                            sidecar_path,
                        )
                        .await;
                }
                Box::pin(self.download_multipart(
                    task_id,
                    source,
                    fingerprint,
                    logical_key,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    remote,
                    chunk_size,
                ))
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_new_transfer(
        &self,
        task_id: &str,
        source: &DownloadSource,
        fingerprint: &str,
        logical_key: &str,
        part_path: &Path,
        parts_dir: &Path,
        concat_path: &Path,
        sidecar_path: &Path,
        remote_hint: Option<RemoteIdentity>,
    ) -> Result<()> {
        let remote = match remote_hint {
            Some(remote) => Some(remote),
            None if self.options.chunk_concurrency > 1 => match self.probe_source(source).await {
                Ok(remote) => Some(remote),
                Err(error) if is_fatal_probe_error(&error) => return Err(error),
                Err(_) => None,
            },
            None => None,
        };
        if let Some(remote) = remote
            && should_use_multipart(&remote, &self.options)
        {
            return Box::pin(self.download_multipart(
                task_id,
                source,
                fingerprint,
                logical_key,
                part_path,
                parts_dir,
                concat_path,
                sidecar_path,
                remote,
                self.options.chunk_size,
            ))
            .await;
        }
        self.download_fresh(
            task_id,
            source,
            fingerprint,
            logical_key,
            part_path,
            sidecar_path,
        )
        .await
    }

    async fn probe_source(&self, source: &DownloadSource) -> Result<RemoteIdentity> {
        let _permit = self.acquire_http_permit().await?;
        let mut headers = build_headers(&source.headers)?;
        headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));
        let response = self.send_source_request(source, headers).await?;
        let status = response.status();

        if status == StatusCode::PARTIAL_CONTENT {
            let range = content_range(&response).ok_or_else(|| {
                AppError::new(
                    "http.invalid_content_range",
                    "range probe returned an invalid Content-Range",
                    true,
                )
            })?;
            if range.start != 0 || range.end != 0 {
                return Err(AppError::new(
                    "http.invalid_content_range",
                    "range probe returned an unexpected byte range",
                    true,
                ));
            }
            let identity = RemoteIdentity::from_response(&response, Some(range.total), true);
            // Drain the 1-byte 206 probe body so HTTP/1.1 keep-alive connections can be reused.
            let _ = response.bytes().await;
            return Ok(identity);
        }
        if status == StatusCode::RANGE_NOT_SATISFIABLE && unsatisfied_total(&response) == Some(0) {
            return Ok(RemoteIdentity::from_response(&response, Some(0), true));
        }
        if status.is_success() {
            let total = response.content_length();
            return Ok(RemoteIdentity::from_response(&response, total, false));
        }
        Err(http_status_with_retry_after(&response))
    }

    async fn download_fresh(
        &self,
        task_id: &str,
        source: &DownloadSource,
        fingerprint: &str,
        logical_key: &str,
        part_path: &Path,
        sidecar_path: &Path,
    ) -> Result<()> {
        let _permit = self.acquire_http_permit().await?;
        let response = self
            .send_source_request(source, build_headers(&source.headers)?)
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(http_status_with_retry_after(&response));
        }

        let identity = if status == StatusCode::PARTIAL_CONTENT {
            let range = content_range(&response).ok_or_else(|| {
                AppError::new(
                    "http.invalid_content_range",
                    "fresh download returned an invalid Content-Range",
                    true,
                )
            })?;
            if range.start != 0 {
                return Err(AppError::new(
                    "http.invalid_content_range",
                    "fresh download did not begin at byte zero",
                    true,
                ));
            }
            RemoteIdentity::from_response(&response, Some(range.total), true)
        } else {
            let total = response.content_length();
            RemoteIdentity::from_response(&response, total, accepts_ranges(&response))
        };

        self.write_response(
            task_id,
            source,
            fingerprint,
            logical_key,
            response,
            part_path,
            sidecar_path,
            0,
            None,
            false,
            identity,
        )
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_resumed(
        &self,
        task_id: &str,
        source: &DownloadSource,
        fingerprint: &str,
        logical_key: &str,
        part_path: &Path,
        parts_dir: &Path,
        concat_path: &Path,
        sidecar_path: &Path,
        initial: u64,
        identity: RemoteIdentity,
    ) -> Result<()> {
        let mut offset = initial;
        let expected_total = identity.total.expect("resumed download has total size");
        self.emit(DownloadEvent::new(DownloadEventKind::Progress {
            task_id: task_id.to_owned(),
            downloaded: offset,
            total: Some(expected_total),
        }));

        while offset < expected_total {
            let _permit = self.acquire_http_permit().await?;
            let mut headers = build_headers(&source.headers)?;
            let range_value = HeaderValue::from_str(&format!("bytes={offset}-")).map_err(|_| {
                AppError::new(
                    "http.invalid_range",
                    "could not construct resume Range header",
                    false,
                )
            })?;
            headers.insert(RANGE, range_value);
            if let Some(if_range) = identity.if_range_value()
                && let Ok(value) = HeaderValue::from_str(if_range)
            {
                headers.insert(IF_RANGE, value);
            }

            let response = self.send_source_request(source, headers).await?;
            let status = response.status();
            if status == StatusCode::OK {
                self.reset_partial_state(
                    task_id,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    "resume.server_restarted",
                    "remote server restarted the response; replacing the partial download",
                )
                .await?;
                let fresh_identity = RemoteIdentity::from_response(
                    &response,
                    response.content_length(),
                    accepts_ranges(&response),
                );
                self.write_response(
                    task_id,
                    source,
                    fingerprint,
                    logical_key,
                    response,
                    part_path,
                    sidecar_path,
                    0,
                    None,
                    false,
                    fresh_identity,
                )
                .await?;
                return Ok(());
            }
            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                drop(_permit);
                self.reset_partial_state(
                    task_id,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    "resume.range_unsatisfiable",
                    "remote server returned 416 Range Not Satisfiable; restarting safely",
                )
                .await?;
                return self
                    .download_fresh(
                        task_id,
                        source,
                        fingerprint,
                        logical_key,
                        part_path,
                        sidecar_path,
                    )
                    .await;
            }
            if status != StatusCode::PARTIAL_CONTENT {
                return Err(http_status_with_retry_after(&response));
            }

            let range = content_range(&response).ok_or_else(|| {
                AppError::new(
                    "http.invalid_content_range",
                    "resume response returned an invalid Content-Range",
                    true,
                )
            })?;
            if range.start != offset || range.total != expected_total {
                drop(_permit);
                self.reset_partial_state(
                    task_id,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    "resume.range_mismatch",
                    "resume response does not match the validated remote object",
                )
                .await?;
                return self
                    .download_fresh(
                        task_id,
                        source,
                        fingerprint,
                        logical_key,
                        part_path,
                        sidecar_path,
                    )
                    .await;
            }
            if header_text(response.headers(), ETAG)
                .is_some_and(|etag| identity.etag.as_deref().is_some_and(|saved| saved != etag))
                || header_text(response.headers(), LAST_MODIFIED).is_some_and(|last_modified| {
                    identity
                        .last_modified
                        .as_deref()
                        .is_some_and(|saved| saved != last_modified)
                })
            {
                drop(_permit);
                self.reset_partial_state(
                    task_id,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    "resume.identity_mismatch",
                    "resume response identity changed; restarting safely",
                )
                .await?;
                return self
                    .download_fresh(
                        task_id,
                        source,
                        fingerprint,
                        logical_key,
                        part_path,
                        sidecar_path,
                    )
                    .await;
            }

            let segment_end_exclusive = range.end.saturating_add(1);
            let written_to = self
                .write_response(
                    task_id,
                    source,
                    fingerprint,
                    logical_key,
                    response,
                    part_path,
                    sidecar_path,
                    offset,
                    Some(segment_end_exclusive),
                    true,
                    identity.clone(),
                )
                .await?;
            if written_to <= offset {
                return Err(AppError::new(
                    "http.short_read",
                    "resume segment made no progress",
                    true,
                ));
            }
            offset = written_to;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_response(
        &self,
        task_id: &str,
        source: &DownloadSource,
        fingerprint: &str,
        logical_key: &str,
        response: Response,
        part_path: &Path,
        sidecar_path: &Path,
        initial: u64,
        segment_expected_end: Option<u64>,
        append: bool,
        identity: RemoteIdentity,
    ) -> Result<u64> {
        let parent = part_path.parent().ok_or_else(|| {
            AppError::new(
                "output.unsafe_path",
                "download target has no parent directory",
                false,
            )
        })?;
        fs::create_dir_all(parent)
            .await
            .map_err(|error| AppError::filesystem("create parent directory", parent, &error))?;

        let metadata = ResumeMetadata {
            schema_version: RESUME_METADATA_VERSION,
            task_id: task_id.to_owned(),
            fingerprint: fingerprint.to_owned(),
            logical_key: logical_key.to_owned(),
            source_url: source.url.clone(),
            total: identity.total,
            etag: identity.etag.clone(),
            last_modified: identity.last_modified.clone(),
            layout: ResumeLayout::Sequential,
            created_at: OffsetDateTime::now_utc(),
        };
        write_resume_metadata(sidecar_path, &metadata).await?;

        let mut options = OpenOptions::new();
        options.create(true).write(true);
        if append {
            options.append(true);
        } else {
            options.truncate(true);
        }
        let mut file = options
            .open(part_path)
            .await
            .map_err(|error| AppError::filesystem("open partial file", part_path, &error))?;

        if append {
            let actual = inspect_partial_file(part_path).await?;
            if actual != initial {
                return Err(AppError::new(
                    "resume.local_size_changed",
                    "partial file size changed while preparing the resume request",
                    true,
                )
                .with_context("expected", initial)
                .with_context("actual", actual));
            }
        }

        let total = identity.total;
        let expected_end = segment_expected_end.or(total);
        let mut downloaded = initial;
        let mut last_emitted = initial;
        let mut next_progress = initial.saturating_add(PROGRESS_INTERVAL_BYTES);
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| AppError::http_request(&error))?;
            let next_downloaded = downloaded.checked_add(chunk.len() as u64);
            if next_downloaded.is_none()
                || expected_end.is_some_and(|limit| next_downloaded.unwrap() > limit)
            {
                drop(file);
                let _ = remove_file_if_exists(part_path).await;
                let _ = remove_file_if_exists(sidecar_path).await;
                return Err(AppError::new(
                    "http.oversized_response",
                    "remote server sent more bytes than declared",
                    false,
                )
                .with_context("expected", expected_end.unwrap_or(0)));
            }
            file.write_all(&chunk)
                .await
                .map_err(|error| AppError::filesystem("write partial file", part_path, &error))?;
            downloaded = next_downloaded.unwrap();
            if downloaded >= next_progress || total.is_some_and(|value| downloaded == value) {
                self.emit(DownloadEvent::new(DownloadEventKind::Progress {
                    task_id: task_id.to_owned(),
                    downloaded,
                    total,
                }));
                last_emitted = downloaded;
                next_progress = downloaded.saturating_add(PROGRESS_INTERVAL_BYTES);
            }
        }
        file.flush()
            .await
            .map_err(|error| AppError::filesystem("flush partial file", part_path, &error))?;
        file.sync_data()
            .await
            .map_err(|error| AppError::filesystem("sync partial file", part_path, &error))?;

        if let Some(expected) = expected_end
            && downloaded != expected
        {
            return Err(AppError::new(
                "http.short_read",
                format!("short download: got {downloaded} of {expected} bytes"),
                true,
            )
            .with_context("downloaded", downloaded)
            .with_context("total", expected));
        }
        if downloaded != last_emitted || (downloaded == 0 && last_emitted == 0) {
            self.emit(DownloadEvent::new(DownloadEventKind::Progress {
                task_id: task_id.to_owned(),
                downloaded,
                total,
            }));
        }
        Ok(downloaded)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_multipart(
        &self,
        task_id: &str,
        source: &DownloadSource,
        fingerprint: &str,
        logical_key: &str,
        part_path: &Path,
        parts_dir: &Path,
        concat_path: &Path,
        sidecar_path: &Path,
        identity: RemoteIdentity,
        chunk_size: u64,
    ) -> Result<()> {
        let total = identity.total.ok_or_else(|| {
            AppError::new(
                "multipart.unknown_size",
                "multipart download requires a known content length",
                false,
            )
        })?;
        let chunks = match build_chunks(total, chunk_size) {
            Ok(chunks) => chunks,
            Err(_) => {
                return self
                    .download_fresh(
                        task_id,
                        source,
                        fingerprint,
                        logical_key,
                        part_path,
                        sidecar_path,
                    )
                    .await;
            }
        };
        if chunks.len() <= 1 {
            return self
                .download_fresh(
                    task_id,
                    source,
                    fingerprint,
                    logical_key,
                    part_path,
                    sidecar_path,
                )
                .await;
        }

        ensure_parts_directory(parts_dir).await?;
        remove_file_if_exists(concat_path).await?;
        let metadata = ResumeMetadata {
            schema_version: RESUME_METADATA_VERSION,
            task_id: task_id.to_owned(),
            fingerprint: fingerprint.to_owned(),
            logical_key: logical_key.to_owned(),
            source_url: source.url.clone(),
            total: Some(total),
            etag: identity.etag.clone(),
            last_modified: identity.last_modified.clone(),
            layout: ResumeLayout::Multipart { chunk_size },
            created_at: OffsetDateTime::now_utc(),
        };
        write_resume_metadata(sidecar_path, &metadata).await?;

        let mut completed = 0_u64;
        let mut pending = Vec::new();
        for chunk in &chunks {
            if chunk_is_complete(parts_dir, *chunk).await? {
                completed += chunk.len();
            } else {
                pending.push(*chunk);
            }
        }
        self.emit(DownloadEvent::new(DownloadEventKind::Progress {
            task_id: task_id.to_owned(),
            downloaded: completed,
            total: Some(total),
        }));

        let progress = Arc::new(AtomicU64::new(completed));
        let batch_result = stream::iter(pending.into_iter().map(Ok::<Chunk, AppError>))
            .try_for_each_concurrent(self.options.chunk_concurrency, |chunk| {
                let progress = Arc::clone(&progress);
                let identity = identity.clone();
                async move {
                    Box::pin(self.download_chunk_with_retries(source, parts_dir, chunk, &identity))
                        .await?;
                    let downloaded =
                        progress.fetch_add(chunk.len(), Ordering::AcqRel) + chunk.len();
                    self.emit(DownloadEvent::new(DownloadEventKind::Progress {
                        task_id: task_id.to_owned(),
                        downloaded,
                        total: Some(total),
                    }));
                    Ok(())
                }
            })
            .await;

        if let Err(error) = batch_result {
            if matches!(
                error.info.code.as_str(),
                "multipart.range_ignored"
                    | "multipart.range_mismatch"
                    | "resume.identity_mismatch"
                    | "resume.range_unsatisfiable"
            ) {
                self.reset_partial_state(
                    task_id,
                    part_path,
                    parts_dir,
                    concat_path,
                    sidecar_path,
                    "multipart.range_unsupported",
                    "remote server rejected multipart ranges; restarting sequentially",
                )
                .await?;
                return self
                    .download_fresh(
                        task_id,
                        source,
                        fingerprint,
                        logical_key,
                        part_path,
                        sidecar_path,
                    )
                    .await;
            }
            return Err(error);
        }

        concatenate_chunks(part_path, concat_path, parts_dir, &chunks, total).await?;
        // Complete part file is now safely assembled; removing .parts is best-effort.
        let _ = remove_dir_if_exists(parts_dir).await;
        self.emit(DownloadEvent::new(DownloadEventKind::Progress {
            task_id: task_id.to_owned(),
            downloaded: total,
            total: Some(total),
        }));
        Ok(())
    }

    async fn download_chunk_with_retries(
        &self,
        source: &DownloadSource,
        parts_dir: &Path,
        chunk: Chunk,
        identity: &RemoteIdentity,
    ) -> Result<()> {
        let mut last_error = None;
        for attempt in 1..=DEFAULT_RETRIES {
            match self
                .download_chunk(source, parts_dir, chunk, identity)
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) => {
                    let retry = error.info.retryable && attempt < DEFAULT_RETRIES;
                    let delay = retry_backoff_delay(attempt, &error);
                    last_error = Some(error);
                    if retry {
                        sleep(delay).await;
                    } else {
                        break;
                    }
                }
            }
        }
        Err(last_error.expect("chunk loop attempted at least once"))
    }

    async fn download_chunk(
        &self,
        source: &DownloadSource,
        parts_dir: &Path,
        chunk: Chunk,
        identity: &RemoteIdentity,
    ) -> Result<()> {
        let _permit = self.acquire_http_permit().await?;
        let mut headers = build_headers(&source.headers)?;
        headers.insert(
            RANGE,
            HeaderValue::from_str(&format!("bytes={}-{}", chunk.start, chunk.end)).map_err(
                |_| {
                    AppError::new(
                        "http.invalid_range",
                        "could not construct multipart Range header",
                        false,
                    )
                },
            )?,
        );
        if let Some(if_range) = identity.if_range_value()
            && let Ok(value) = HeaderValue::from_str(if_range)
        {
            headers.insert(IF_RANGE, value);
        }
        let response = self.send_source_request(source, headers).await?;
        if response.status() == StatusCode::OK {
            return Err(AppError::new(
                "multipart.range_ignored",
                "remote server ignored a multipart Range request",
                false,
            ));
        }
        if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            return Err(AppError::new(
                "resume.range_unsatisfiable",
                "remote server returned 416 for multipart chunk",
                false,
            ));
        }
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(http_status_with_retry_after(&response));
        }
        let range = content_range(&response).ok_or_else(|| {
            AppError::new(
                "multipart.range_mismatch",
                "multipart response returned an invalid Content-Range",
                false,
            )
        })?;
        if range.start != chunk.start
            || range.end != chunk.end
            || Some(range.total) != identity.total
        {
            return Err(AppError::new(
                "multipart.range_mismatch",
                "multipart response range does not match the requested chunk",
                false,
            ));
        }
        if header_text(response.headers(), ETAG)
            .is_some_and(|etag| identity.etag.as_deref().is_some_and(|saved| saved != etag))
            || header_text(response.headers(), LAST_MODIFIED).is_some_and(|last_modified| {
                identity
                    .last_modified
                    .as_deref()
                    .is_some_and(|saved| saved != last_modified)
            })
        {
            return Err(AppError::new(
                "resume.identity_mismatch",
                "multipart response identity changed",
                false,
            ));
        }

        let path = chunk_path(parts_dir, chunk);
        let temporary = append_suffix(&path, ".tmp");
        remove_file_if_exists(&temporary).await?;
        remove_file_if_exists(&path).await?;
        let chunk_result = async {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)
                .await
                .map_err(|error| {
                    AppError::filesystem("open multipart chunk", &temporary, &error)
                })?;
            let mut written = 0_u64;
            let expected = chunk.len();
            let mut body = response.bytes_stream();
            while let Some(bytes) = body.next().await {
                let bytes = bytes.map_err(|error| AppError::http_request(&error))?;
                let next_written = written.checked_add(bytes.len() as u64);
                if next_written.is_none() || next_written.unwrap() > expected {
                    return Err(AppError::new(
                        "http.oversized_response",
                        format!(
                            "multipart chunk {} exceeded declared length of {expected} bytes",
                            chunk.index
                        ),
                        false,
                    ));
                }
                file.write_all(&bytes).await.map_err(|error| {
                    AppError::filesystem("write multipart chunk", &temporary, &error)
                })?;
                written = next_written.unwrap();
            }
            file.flush().await.map_err(|error| {
                AppError::filesystem("flush multipart chunk", &temporary, &error)
            })?;
            file.sync_data().await.map_err(|error| {
                AppError::filesystem("sync multipart chunk", &temporary, &error)
            })?;
            drop(file);
            if written != expected {
                return Err(AppError::new(
                    "http.short_read",
                    format!(
                        "multipart chunk {} was short: got {written} of {expected} bytes",
                        chunk.index,
                    ),
                    true,
                ));
            }
            private_fs::atomic_replace(&temporary, &path).await
        }
        .await;
        if chunk_result.is_err() {
            let _ = remove_file_if_exists(&temporary).await;
        }
        chunk_result
    }

    async fn acquire_http_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.http_permits)
            .acquire_owned()
            .await
            .map_err(|_| {
                AppError::new(
                    "internal.concurrency_closed",
                    "HTTP concurrency limiter closed",
                    false,
                )
            })
    }

    async fn send_source_request(
        &self,
        source: &DownloadSource,
        headers: HeaderMap,
    ) -> Result<Response> {
        const MAX_REDIRECTS: usize = 10;
        let initial_url =
            Url::parse(&source.url).map_err(|_| AppError::invalid_plan("invalid source URL"))?;
        let initial_is_loopback = is_loopback_host(&initial_url);
        let mut url = initial_url.clone();
        for redirect_count in 0..=MAX_REDIRECTS {
            let same_origin = url.origin() == initial_url.origin();
            let mut request_headers = if same_origin {
                headers.clone()
            } else {
                filter_cross_origin_headers(&headers)
            };
            if let Some(auth_ref) = source.auth_ref.as_deref() {
                let cookie = self
                    .credentials
                    .cookie_for_reference(auth_ref, &url)
                    .await?;
                request_headers.insert(
                    COOKIE,
                    HeaderValue::from_str(&cookie).map_err(|_| {
                        AppError::new(
                            "auth.invalid_credential",
                            "the local credential profile contains an invalid Cookie header",
                            false,
                        )
                        .with_context("authRef", auth_ref)
                    })?,
                );
            }
            let response = self
                .client
                .get(url.clone())
                .headers(request_headers)
                .send()
                .await
                .map_err(|error| AppError::http_request(&error))?;
            if !is_followed_redirect_status(response.status()) {
                return Ok(response);
            }
            let Some(location) = response.headers().get(LOCATION) else {
                return Ok(response);
            };
            if redirect_count == MAX_REDIRECTS {
                return Err(AppError::new(
                    "http.redirect_limit",
                    "download source exceeded the redirect limit",
                    false,
                ));
            }
            let location = location.to_str().map_err(|_| {
                AppError::new(
                    "http.invalid_redirect",
                    "download source returned an invalid Location header",
                    false,
                )
            })?;
            let next = url.join(location).map_err(|_| {
                AppError::new(
                    "http.invalid_redirect",
                    "download source returned an invalid redirect URL",
                    false,
                )
            })?;
            if !matches!(next.scheme(), "http" | "https")
                || next.host_str().is_none()
                || !next.username().is_empty()
                || next.password().is_some()
                || (url.scheme() == "https" && next.scheme() != "https")
                || (!initial_is_loopback && is_restricted_redirect_host(&next))
            {
                return Err(AppError::new(
                    "http.unsafe_redirect",
                    "download source redirected to an unsafe URL",
                    false,
                ));
            }
            url = next;
        }
        unreachable!("redirect loop returns at its configured limit")
    }

    #[allow(clippy::too_many_arguments)]
    async fn reset_partial_state(
        &self,
        task_id: &str,
        part_path: &Path,
        parts_dir: &Path,
        concat_path: &Path,
        sidecar_path: &Path,
        code: &str,
        message: &str,
    ) -> Result<()> {
        let existed = path_exists(part_path).await?
            || path_exists(parts_dir).await?
            || path_exists(concat_path).await?
            || path_exists(sidecar_path).await?;
        remove_file_if_exists(part_path).await?;
        remove_file_if_exists(concat_path).await?;
        remove_dir_if_exists(parts_dir).await?;
        remove_file_if_exists(sidecar_path).await?;
        if existed {
            self.emit(DownloadEvent::new(DownloadEventKind::Reset {
                task_id: task_id.to_owned(),
                path: part_path.to_string_lossy().to_string(),
                reason: SkipInfo {
                    code: code.to_owned(),
                    message: message.to_owned(),
                },
            }));
        }
        Ok(())
    }

    fn emit(&self, event: DownloadEvent) {
        self.sink.emit(&event);
    }

    async fn prepare_target(
        &self,
        output_root: &Path,
        relative_path: &str,
        collision: CollisionPolicy,
    ) -> Result<PreparedTarget> {
        let target = join_portable_path(output_root, relative_path);
        let parent = target.parent().ok_or_else(|| {
            AppError::new(
                "output.unsafe_path",
                "output relativePath has no parent directory",
                false,
            )
        })?;
        ensure_safe_parent(output_root, parent).await?;

        let exists = match fs::symlink_metadata(&target).await {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(AppError::new(
                        "output.symlink",
                        "refusing to write through an output symlink",
                        false,
                    )
                    .with_context("path", target.to_string_lossy().to_string()));
                }
                if !metadata.is_file() {
                    return Err(AppError::new(
                        "filesystem.not_file",
                        "output target exists and is not a regular file",
                        false,
                    )
                    .with_context("path", target.to_string_lossy().to_string()));
                }
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(AppError::filesystem(
                    "inspect output target",
                    &target,
                    &error,
                ));
            }
        };

        let already_reserved = !self.try_reserve_target(&target);
        if exists || already_reserved {
            match collision {
                CollisionPolicy::Skip => return Ok(PreparedTarget::Skipped(target)),
                CollisionPolicy::Overwrite => {
                    // Never delete the completed target file upfront; only clear stale
                    // temporary/resume state and atomically replace target after success.
                    remove_download_temp_state(&target).await?;
                    return Ok(PreparedTarget::Ready(target));
                }
                CollisionPolicy::Rename => {
                    return Ok(PreparedTarget::Ready(
                        self.allocate_renamed_target(&target).await?,
                    ));
                }
            }
        }
        if collision == CollisionPolicy::Overwrite {
            remove_download_temp_state(&target).await?;
        }
        Ok(PreparedTarget::Ready(target))
    }

    fn try_reserve_target(&self, path: &Path) -> bool {
        let key = path.to_string_lossy().to_ascii_lowercase();
        self.reserved_targets
            .lock()
            .map(|mut reserved| reserved.insert(key))
            .unwrap_or(true)
    }

    async fn allocate_renamed_target(&self, target: &Path) -> Result<PathBuf> {
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        let filename = target
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| {
                AppError::new("output.invalid_filename", "invalid output filename", false)
            })?;
        let path = Path::new(filename);
        let extension = path.extension().and_then(|value| value.to_str());
        let stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or(filename);

        for index in 1..10_000 {
            let candidate_name = match extension {
                Some(extension) => format!("{stem} ({index}).{extension}"),
                None => format!("{stem} ({index})"),
            };
            let candidate = parent.join(candidate_name);
            if !self.try_reserve_target(&candidate) {
                continue;
            }
            match fs::symlink_metadata(&candidate).await {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
                Ok(_) => continue,
                Err(error) => {
                    return Err(AppError::filesystem(
                        "inspect renamed output target",
                        &candidate,
                        &error,
                    ));
                }
            }
        }
        Err(AppError::new(
            "output.name_exhausted",
            "could not allocate a unique output filename",
            false,
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeMetadata {
    schema_version: u32,
    task_id: String,
    fingerprint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    logical_key: String,
    source_url: String,
    total: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    layout: ResumeLayout,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum ResumeLayout {
    Sequential,
    Multipart {
        #[serde(rename = "chunkSize")]
        chunk_size: u64,
    },
}

enum ResumeMetadataState {
    Missing,
    Invalid,
    Valid(ResumeMetadata),
}

#[derive(Debug, Clone, Copy)]
struct Chunk {
    index: usize,
    start: u64,
    end: u64,
}

impl Chunk {
    fn len(self) -> u64 {
        self.end - self.start + 1
    }
}

#[derive(Debug, Clone)]
struct RemoteIdentity {
    total: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    supports_ranges: bool,
}

impl RemoteIdentity {
    fn from_response(response: &Response, total: Option<u64>, supports_ranges: bool) -> Self {
        Self {
            total,
            etag: header_text(response.headers(), ETAG).map(str::to_owned),
            last_modified: header_text(response.headers(), LAST_MODIFIED).map(str::to_owned),
            supports_ranges,
        }
    }

    fn if_range_value(&self) -> Option<&str> {
        self.etag
            .as_deref()
            .filter(|etag| !etag.trim_start().starts_with("W/"))
            .or(self.last_modified.as_deref())
    }
}

#[derive(Debug, Clone, Copy)]
struct ParsedContentRange {
    start: u64,
    end: u64,
    total: u64,
}

#[derive(Default)]
struct TaskOutcome {
    artifacts: Vec<ArtifactRecord>,
    failures: Vec<FailureRecord>,
    skipped: Vec<SkippedRecord>,
}

enum FileOutcome {
    Artifact {
        record: ArtifactRecord,
        path: PathBuf,
    },
    Skipped {
        record: SkippedRecord,
        path: PathBuf,
    },
}

enum PreparedTarget {
    Ready(PathBuf),
    Skipped(PathBuf),
}

async fn remove_download_temp_state(target: &Path) -> Result<()> {
    let part_path = append_suffix(target, ".part");
    let sidecar_path = append_suffix(target, ".easydl.json");
    remove_file_if_exists(&part_path).await?;
    remove_file_if_exists(&append_suffix(&part_path, ".concat")).await?;
    remove_file_if_exists(&append_suffix(&part_path, ".ziptmp")).await?;
    remove_dir_if_exists(&append_suffix(target, ".parts")).await?;
    remove_file_if_exists(&sidecar_path).await?;
    remove_file_if_exists(&append_suffix(&sidecar_path, ".tmp")).await?;
    Ok(())
}

async fn publish_file(part_path: &Path, target: &Path, collision: CollisionPolicy) -> Result<()> {
    if collision == CollisionPolicy::Overwrite {
        return private_fs::atomic_replace(part_path, target).await;
    }
    #[cfg(unix)]
    {
        match fs::hard_link(part_path, target).await {
            Ok(()) => {
                let _ = remove_file_if_exists(part_path).await;
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(AppError::new(
                    "filesystem.exists",
                    "output target was created concurrently before download finalized",
                    false,
                )
                .with_context("path", target.to_string_lossy().to_string()));
            }
            Err(_) => {
                // Fall back to atomic rename on filesystems that disallow hard links.
            }
        }
    }
    private_fs::atomic_replace(part_path, target).await
}

async fn ensure_safe_parent(output_root: &Path, parent: &Path) -> Result<()> {
    let relative = parent.strip_prefix(output_root).map_err(|_| {
        AppError::new(
            "output.unsafe_path",
            "output target escapes output root",
            false,
        )
    })?;
    let mut current = output_root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current).await {
            Ok(metadata) => validate_output_directory(&current, &metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::create_dir(&current).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(&current).await.map_err(|error| {
                            AppError::filesystem("inspect output directory", &current, &error)
                        })?;
                        validate_output_directory(&current, &metadata)?;
                    }
                    Err(error) => {
                        return Err(AppError::filesystem(
                            "create output directory",
                            &current,
                            &error,
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(AppError::filesystem(
                    "inspect output directory",
                    &current,
                    &error,
                ));
            }
        }
    }
    Ok(())
}

fn validate_output_directory(path: &Path, metadata: &std::fs::Metadata) -> Result<()> {
    if metadata.file_type().is_symlink() {
        return Err(AppError::new(
            "output.symlink",
            "refusing to traverse an output symlink",
            false,
        )
        .with_context("path", path.to_string_lossy().to_string()));
    }
    if !metadata.is_dir() {
        return Err(AppError::new(
            "filesystem.not_directory",
            "an output path ancestor is not a directory",
            false,
        )
        .with_context("path", path.to_string_lossy().to_string()));
    }
    Ok(())
}

fn should_use_multipart(identity: &RemoteIdentity, options: &ExecuteOptions) -> bool {
    identity.supports_ranges
        && options.chunk_concurrency > 1
        && options.chunk_size >= MIN_CHUNK_SIZE
        && identity.total.is_some_and(|total| {
            total >= options.multipart_threshold
                && total > options.chunk_size
                && total.div_ceil(options.chunk_size) <= MAX_CHUNKS as u64
        })
}

fn build_chunks(total: u64, chunk_size: u64) -> Result<Vec<Chunk>> {
    if chunk_size < MIN_CHUNK_SIZE {
        return Err(AppError::new(
            "config.invalid",
            format!("chunkSize must be at least {MIN_CHUNK_SIZE} bytes"),
            false,
        ));
    }
    let count = total.div_ceil(chunk_size);
    if count > MAX_CHUNKS as u64 {
        return Err(AppError::new(
            "multipart.too_many_chunks",
            format!("multipart download would require {count} chunks (maximum {MAX_CHUNKS})"),
            false,
        ));
    }
    let mut chunks = Vec::with_capacity(count as usize);
    let mut start = 0_u64;
    let mut index = 0_usize;
    while start < total {
        let end = start.saturating_add(chunk_size - 1).min(total - 1);
        chunks.push(Chunk { index, start, end });
        if end == u64::MAX {
            break;
        }
        start = end + 1;
        index += 1;
    }
    Ok(chunks)
}

fn chunk_path(parts_dir: &Path, chunk: Chunk) -> PathBuf {
    parts_dir.join(format!(
        "chunk_{:05}_{}_{}.part",
        chunk.index, chunk.start, chunk.end
    ))
}

async fn inspect_parts_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(AppError::filesystem(
            "inspect multipart directory",
            path,
            &error,
        )),
        Ok(metadata) if metadata.file_type().is_symlink() => Err(AppError::new(
            "output.symlink",
            "refusing to use a symlink as multipart download state",
            false,
        )
        .with_context("path", path.to_string_lossy().to_string())),
        Ok(metadata) if !metadata.is_dir() => Err(AppError::new(
            "filesystem.invalid_state",
            "multipart state path is not a directory",
            false,
        )
        .with_context("path", path.to_string_lossy().to_string())),
        Ok(_) => Ok(true),
    }
}

async fn ensure_parts_directory(path: &Path) -> Result<()> {
    if inspect_parts_directory(path).await? {
        return Ok(());
    }
    fs::create_dir(path)
        .await
        .map_err(|error| AppError::filesystem("create multipart directory", path, &error))
}

async fn chunk_is_complete(parts_dir: &Path, chunk: Chunk) -> Result<bool> {
    let path = chunk_path(parts_dir, chunk);
    match fs::symlink_metadata(&path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(AppError::filesystem(
            "inspect multipart chunk",
            &path,
            &error,
        )),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            remove_file_if_exists(&path).await?;
            Ok(false)
        }
        Ok(metadata) if !metadata.is_file() => Err(AppError::new(
            "filesystem.invalid_state",
            "multipart chunk path is not a regular file",
            false,
        )
        .with_context("path", path.to_string_lossy().to_string())),
        Ok(metadata) if metadata.len() == chunk.len() => Ok(true),
        Ok(_) => {
            remove_file_if_exists(&path).await?;
            Ok(false)
        }
    }
}

async fn concatenate_chunks(
    part_path: &Path,
    concat_path: &Path,
    parts_dir: &Path,
    chunks: &[Chunk],
    total: u64,
) -> Result<()> {
    remove_file_if_exists(concat_path).await?;
    let result = async {
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(concat_path)
            .await
            .map_err(|error| {
                AppError::filesystem("open multipart concat file", concat_path, &error)
            })?;
        for chunk in chunks {
            let path = chunk_path(parts_dir, *chunk);
            let mut input = fs::File::open(&path)
                .await
                .map_err(|error| AppError::filesystem("open multipart chunk", &path, &error))?;
            let copied = tokio::io::copy(&mut input, &mut output)
                .await
                .map_err(|error| {
                    AppError::filesystem("concatenate multipart chunk", &path, &error)
                })?;
            if copied != chunk.len() {
                return Err(AppError::new(
                    "multipart.concat_mismatch",
                    "multipart chunk changed during concatenation",
                    true,
                ));
            }
        }
        output.flush().await.map_err(|error| {
            AppError::filesystem("flush multipart concat file", concat_path, &error)
        })?;
        output.sync_data().await.map_err(|error| {
            AppError::filesystem("sync multipart concat file", concat_path, &error)
        })?;
        drop(output);
        let size = inspect_partial_file(concat_path).await?;
        if size != total {
            return Err(AppError::new(
                "multipart.concat_mismatch",
                format!("multipart concat size mismatch: got {size} of {total} bytes"),
                true,
            ));
        }
        private_fs::atomic_replace(concat_path, part_path).await
    }
    .await;
    if result.is_err() {
        let _ = remove_file_if_exists(concat_path).await;
    }
    result
}

fn validate_resume_identity(
    metadata: &ResumeMetadata,
    task_id: &str,
    fingerprint: &str,
    logical_key: &str,
    source_url: &str,
    remote: &RemoteIdentity,
    part_size: u64,
) -> std::result::Result<(), SkipInfo> {
    let mismatch = || SkipInfo {
        code: "resume.identity_mismatch".to_owned(),
        message: "partial download does not match the current remote object".to_owned(),
    };
    if metadata.schema_version != RESUME_METADATA_VERSION
        || metadata.task_id != task_id
        || metadata.total.is_none()
        || metadata.total != remote.total
        || remote.total.is_some_and(|total| part_size > total)
    {
        return Err(mismatch());
    }
    // RFC 9110 §14.2: weak ETags cannot validate byte-range assembly.
    if metadata.etag.as_deref().is_some_and(is_weak_etag)
        || remote.etag.as_deref().is_some_and(is_weak_etag)
    {
        return Err(mismatch());
    }
    if metadata.etag != remote.etag || metadata.last_modified != remote.last_modified {
        return Err(mismatch());
    }
    if metadata.fingerprint == fingerprint && metadata.source_url == source_url {
        return Ok(());
    }
    // Allow resuming across refreshed signed CDN URLs when the logical asset matches
    // and at least one strong remote validator (strong ETag or Last-Modified) matches.
    let has_strong_validator = metadata
        .etag
        .as_deref()
        .is_some_and(|etag| !is_weak_etag(etag))
        || metadata.last_modified.is_some();
    if !metadata.logical_key.is_empty()
        && metadata.logical_key == logical_key
        && has_strong_validator
    {
        return Ok(());
    }
    Err(mismatch())
}

fn is_weak_etag(etag: &str) -> bool {
    let trimmed = etag.trim_start();
    trimmed.starts_with("W/") || trimmed.starts_with("w/")
}

fn archive_entry_task_id(task_id: &str, entry_id: &str) -> String {
    format!("{task_id}:{entry_id}")
}

fn archive_logical_fingerprint(
    task_id: &str,
    relative_path: &str,
    entries: &[ArchiveEntry],
) -> Result<String> {
    let logical_entries = entries
        .iter()
        .map(|entry| (&entry.id, &entry.path))
        .collect::<Vec<_>>();
    fingerprint(&(task_id, relative_path, logical_entries))
}

fn mux_track_task_id(task_id: &str, track_id: &str) -> String {
    format!("{task_id}:{track_id}")
}

fn source_fingerprint(
    task_id: &str,
    relative_path: &str,
    source: &DownloadSource,
) -> Result<String> {
    fingerprint(&(task_id, relative_path, source))
}

fn logical_source_key(
    task_id: &str,
    relative_path: &str,
    source: &DownloadSource,
) -> Result<String> {
    fingerprint(&(task_id, relative_path, &source.auth_ref))
}

fn fingerprint(value: &impl Serialize) -> Result<String> {
    let encoded = serde_json::to_vec(value).map_err(|_| {
        AppError::new(
            "internal.fingerprint_failed",
            "failed to fingerprint download task",
            false,
        )
    })?;
    let digest = Sha256::digest(encoded);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut output, "{byte:02x}").expect("writing to String cannot fail");
    }
    Ok(output)
}

async fn load_resume_metadata(path: &Path) -> Result<ResumeMetadataState> {
    match fs::symlink_metadata(path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ResumeMetadataState::Missing);
        }
        Err(error) => {
            return Err(AppError::filesystem(
                "inspect resume metadata",
                path,
                &error,
            ));
        }
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Ok(ResumeMetadataState::Invalid);
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(AppError::new(
                "filesystem.invalid_state",
                "resume metadata path is not a regular file",
                false,
            )
            .with_context("path", path.to_string_lossy().to_string()));
        }
        Ok(_) => {}
    }

    let bytes = fs::read(path)
        .await
        .map_err(|error| AppError::filesystem("read resume metadata", path, &error))?;
    Ok(match serde_json::from_slice(&bytes) {
        Ok(metadata) => ResumeMetadataState::Valid(metadata),
        Err(_) => ResumeMetadataState::Invalid,
    })
}

async fn write_resume_metadata(path: &Path, metadata: &ResumeMetadata) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(metadata).map_err(|_| {
        AppError::new(
            "internal.metadata_serialize_failed",
            "failed to serialize resume metadata",
            false,
        )
    })?;
    let temporary = append_suffix(path, ".tmp");
    remove_file_if_exists(&temporary).await?;
    let result = async {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options
            .open(&temporary)
            .await
            .map_err(|error| AppError::filesystem("open resume metadata", &temporary, &error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .await
                .map_err(|error| {
                    AppError::filesystem("secure resume metadata", &temporary, &error)
                })?;
        }
        file.write_all(&bytes)
            .await
            .map_err(|error| AppError::filesystem("write resume metadata", &temporary, &error))?;
        file.write_all(b"\n")
            .await
            .map_err(|error| AppError::filesystem("write resume metadata", &temporary, &error))?;
        file.flush()
            .await
            .map_err(|error| AppError::filesystem("flush resume metadata", &temporary, &error))?;
        file.sync_data()
            .await
            .map_err(|error| AppError::filesystem("sync resume metadata", &temporary, &error))?;
        drop(file);
        private_fs::atomic_replace(&temporary, path).await
    }
    .await;
    if result.is_err() {
        let _ = remove_file_if_exists(&temporary).await;
    }
    result
}

fn content_range(response: &Response) -> Option<ParsedContentRange> {
    parse_content_range(response.headers().get(CONTENT_RANGE)?.to_str().ok()?)
}

fn parse_content_range(value: &str) -> Option<ParsedContentRange> {
    let trimmed = value.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes ") {
        return None;
    }
    let value = trimmed[6..].trim_start();
    let (range, total) = value.split_once('/')?;
    if total == "*" {
        return None;
    }
    let (start, end) = range.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    let total = total.parse().ok()?;
    if end < start || total == 0 || end >= total {
        return None;
    }
    Some(ParsedContentRange { start, end, total })
}

fn unsatisfied_total(response: &Response) -> Option<u64> {
    let value = response.headers().get(CONTENT_RANGE)?.to_str().ok()?.trim();
    if value.len() < 8 || !value[..8].eq_ignore_ascii_case("bytes */") {
        return None;
    }
    value[8..].trim().parse().ok()
}

fn is_followed_redirect_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

fn filter_cross_origin_headers(headers: &HeaderMap) -> HeaderMap {
    let mut filtered = HeaderMap::new();
    for (name, value) in headers {
        if *name == RANGE
            || *name == IF_RANGE
            || *name == USER_AGENT
            || *name == ACCEPT
            || *name == REFERER
        {
            filtered.append(name.clone(), value.clone());
        }
    }
    filtered
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn is_restricted_redirect_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => {
            let lower = domain.to_ascii_lowercase();
            lower == "localhost"
                || lower.ends_with(".localhost")
                || lower == "metadata.google.internal"
        }
        Some(Host::Ipv4(ip)) => is_restricted_ip(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => is_restricted_ip(IpAddr::V6(ip)),
        None => true,
    }
}

fn is_restricted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                // Carrier-grade NAT 100.64.0.0/10
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_restricted_ip(IpAddr::V4(mapped));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local fc00::/7 and link-local fe80::/10
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn is_fatal_probe_error(error: &AppError) -> bool {
    error.info.code.starts_with("auth.")
        || matches!(
            error.info.code.as_str(),
            "http.unauthorized"
                | "http.forbidden"
                | "http.not_found"
                | "http.gone"
                | "http.unsafe_redirect"
                | "http.invalid_redirect"
                | "http.redirect_limit"
        )
}

fn http_status_with_retry_after(response: &Response) -> AppError {
    let mut error = AppError::http_status(response.status());
    if matches!(response.status().as_u16(), 429 | 503)
        && let Some(seconds) = parse_retry_after_seconds(response.headers())
    {
        error = error.with_context("retryAfterSeconds", seconds);
    }
    error
}

fn parse_retry_after_seconds(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    value.parse::<u64>().ok()
}

fn retry_backoff_delay(attempt: usize, error: &AppError) -> Duration {
    if let Some(seconds) = error
        .info
        .context
        .get("retryAfterSeconds")
        .and_then(|value| value.as_u64())
    {
        return Duration::from_secs(seconds).min(MAX_RETRY_AFTER);
    }
    let shift = attempt.saturating_sub(1).min(4) as u32;
    let base_ms = 250_u64.saturating_mul(1_u64 << shift);
    let jitter_ms = RandomState::new().hash_one(attempt) % (base_ms / 2).max(1);
    Duration::from_millis(base_ms + jitter_ms).min(MAX_RETRY_AFTER)
}

fn accepts_ranges(response: &Response) -> bool {
    response
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("bytes"))
}

fn header_text(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

async fn inspect_partial_file(path: &Path) -> Result<u64> {
    match fs::symlink_metadata(path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(AppError::filesystem("inspect partial file", path, &error)),
        Ok(metadata) if metadata.file_type().is_symlink() => Err(AppError::new(
            "output.symlink",
            "refusing to use a symlink as partial download state",
            false,
        )
        .with_context("path", path.to_string_lossy().to_string())),
        Ok(metadata) if !metadata.is_file() => Err(AppError::new(
            "filesystem.invalid_state",
            "partial download path is not a regular file",
            false,
        )
        .with_context("path", path.to_string_lossy().to_string())),
        Ok(metadata) => Ok(metadata.len()),
    }
}

async fn path_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(AppError::filesystem("inspect download state", path, &error)),
    }
}

fn join_portable_path(root: &Path, relative_path: &str) -> PathBuf {
    relative_path
        .split('/')
        .fold(root.to_path_buf(), |path, component| path.join(component))
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value: OsString = path.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}

async fn remove_dir_if_exists(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AppError::filesystem("remove directory", path, &error)),
    }
}

async fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AppError::filesystem("remove file", path, &error)),
    }
}

async fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    let mut file = fs::File::open(path)
        .await
        .map_err(|error| AppError::filesystem("open file for dedupe", path, &error))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| AppError::filesystem("read file for dedupe", path, &error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

fn build_headers(values: &std::collections::BTreeMap<String, String>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in values {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| AppError::invalid_plan(format!("invalid HTTP header name: {name}")))?;
        let value = HeaderValue::from_str(value)
            .map_err(|_| AppError::invalid_plan(format!("invalid HTTP header value for {name}")))?;
        headers.insert(name, value);
    }
    Ok(headers)
}
