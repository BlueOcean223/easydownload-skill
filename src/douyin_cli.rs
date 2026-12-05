//! 抖音开放平台 CLI (`douyin-open-cli`) 集成封装。
//!
//! 临时短路说明（有待观察）：抖音官方 `douyin-open-cli` 更新至 v1.0.12 后移除了
//! `comment list`、`comment reply-list`、`video get`、`user profile` 等核心命令并大幅收紧授权范围，
//! 当前 CLI 入口已暂时隐藏相关命令与参数；底层适配与解析代码暂予保留，待官方后续动态明确后再决定恢复或清理。

use std::{
    collections::{BTreeMap, HashSet},
    env, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::OnceLock,
    time::{Duration, Instant},
};

use futures_util::{StreamExt, stream};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::{
    fs,
    io::AsyncReadExt,
    process::{ChildStderr, Command},
    time::sleep,
};
use url::Url;

use crate::errors::{AppError, Result};

const DEFAULT_BINARY_NAME: &str = "douyin-open-cli";
const COMMENT_LIST_SCOPE: &str = "user.video.list.info";
const DEFAULT_PAGE_SIZE: usize = 50;
const DEFAULT_MAX_PAGES: usize = 20;
const DEFAULT_MAX_REPLY_THREADS: usize = 200;
const DEFAULT_ALL_MODE_MAX_REPLY_THREADS: usize = 500;
const DEFAULT_REPLY_CONCURRENCY: usize = 5;
const STDERR_LIMIT: usize = 16 * 1024;
const STDOUT_LIMIT: usize = 16 * 1024 * 1024;
const MAX_DIAGNOSTIC_BYTES: usize = 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(45);

const REPLY_PRIORITY_KEYWORDS: &[&str] = &[
    "壁纸", "原图", "求图", "求", "屏保", "头像", "图", "张", "第一", "第二", "第三", "第四",
    "第五", "最后", "主包", "爱播", "主播", "博主",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentScanMode {
    Top,
    #[default]
    Smart,
    All,
}

#[derive(Debug, Clone)]
pub struct CommentScanOptions {
    pub mode: CommentScanMode,
    pub author_only: bool,
    pub max_pages: usize,
    pub max_reply_threads: Option<usize>,
    pub reply_concurrency: usize,
}

impl Default for CommentScanOptions {
    fn default() -> Self {
        Self {
            mode: CommentScanMode::Smart,
            author_only: false,
            max_pages: DEFAULT_MAX_PAGES,
            max_reply_threads: None,
            reply_concurrency: DEFAULT_REPLY_CONCURRENCY,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DouyinQrSession {
    pub platform: String,
    pub status: String,
    pub logged_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qr_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DouyinAuthPollResult {
    pub platform: String,
    pub status: String,
    pub logged_in: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DouyinLoginStatus {
    pub platform: String,
    pub cli_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_path: Option<String>,
    pub logged_in: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_scopes: Vec<String>,
    pub comments_ready: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DouyinLogoutResult {
    pub platform: String,
    pub logged_in: bool,
    pub cleared: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DouyinVideoMeta {
    pub title: Option<String>,
    pub cover: Option<String>,
    pub author_open_uid: Option<String>,
    pub comment_count: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct DouyinCommentImage {
    pub comment_id: String,
    pub parent_comment_id: Option<String>,
    pub is_reply: bool,
    pub is_author: bool,
    pub author: Option<String>,
    pub text: Option<String>,
    pub digg_count: u64,
    pub create_time: Option<i64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub uri: Option<String>,
    pub urls: Vec<String>,
    pub earliest_expires_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone)]
pub struct CommentScanOutcome {
    pub video_meta: DouyinVideoMeta,
    pub total_comments: u64,
    pub scanned_top_comments: usize,
    pub scanned_reply_threads: usize,
    pub requires_login: bool,
    pub images: Vec<DouyinCommentImage>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DouyinCli {
    binary: PathBuf,
    proxy: Option<String>,
}

impl DouyinCli {
    pub async fn discover(configured: Option<&Path>, proxy: Option<String>) -> Result<Self> {
        let proxy = match proxy
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(raw) => {
                let _ = crate::build_proxy(raw)?;
                Some(raw.to_owned())
            }
            None => None,
        };
        let binary = locate_douyin_cli(configured).await?;
        Ok(Self { binary, proxy })
    }

    pub fn binary_path(&self) -> &Path {
        &self.binary
    }

    pub async fn status(&self) -> Result<DouyinLoginStatus> {
        let payload = self.run_json_with_retry(&["auth", "status"]).await?;
        ensure_ok(&payload, "check douyin auth status")?;
        let data = payload.get("data").and_then(Value::as_object);
        let logged_in = data
            .and_then(|d| d.get("logged_in"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let credential_status = data.and_then(|d| string_field(d, "credential_status"));
        let expires_at = data.and_then(|d| string_field(d, "expires_at"));
        let open_id = data.and_then(|d| string_field(d, "open_id"));
        let missing_scopes = data
            .and_then(|d| d.get("missing_scopes"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let has_comment_scope = !missing_scopes
            .iter()
            .any(|scope| scope == COMMENT_LIST_SCOPE);
        let token_expired = data
            .and_then(|d| d.get("token_expired"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let comments_ready = logged_in
            && has_comment_scope
            && !matches!(
                credential_status.as_deref(),
                Some("missing" | "credentials_missing" | "token_missing" | "invalid")
            )
            && !(token_expired && credential_status.as_deref() == Some("expired"));

        Ok(DouyinLoginStatus {
            platform: "douyin".to_owned(),
            cli_available: true,
            cli_path: Some(self.binary.to_string_lossy().to_string()),
            logged_in,
            credential_status,
            expires_at,
            open_id,
            missing_scopes,
            comments_ready,
        })
    }

    pub async fn create_session(&self) -> Result<DouyinQrSession> {
        let payload = self
            .run_json_once(&["auth", "login", "--begin"], COMMAND_TIMEOUT)
            .await?;
        ensure_ok(&payload, "start douyin QR login")?;
        let data = payload
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                AppError::new(
                    "douyin_cli.invalid_response",
                    "douyin-open-cli auth login --begin returned no data",
                    false,
                )
            })?;
        let status = string_field(data, "status").unwrap_or_else(|| "pending".to_owned());
        let logged_in = data
            .get("logged_in")
            .and_then(Value::as_bool)
            .unwrap_or(status == "success");
        Ok(DouyinQrSession {
            platform: "douyin".to_owned(),
            status,
            logged_in,
            url: string_field(data, "verification_url"),
            qr_path: string_field(data, "qr_image_path"),
            expires_at: string_field(data, "expires_at"),
            retry_after_seconds: data.get("retry_after_seconds").and_then(Value::as_u64),
        })
    }

    pub async fn poll_session(&self) -> Result<DouyinAuthPollResult> {
        self.poll_session_with_timeout(COMMAND_TIMEOUT).await
    }

    async fn poll_session_with_timeout(&self, timeout: Duration) -> Result<DouyinAuthPollResult> {
        let payload = self
            .run_json_once(&["auth", "login", "--complete"], timeout)
            .await?;
        if !payload.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let err_code = payload
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let err_msg = payload
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("douyin QR login failed");
            if matches!(err_code, "AUTH_PENDING" | "PENDING") {
                return Ok(DouyinAuthPollResult {
                    platform: "douyin".to_owned(),
                    status: "pending".to_owned(),
                    logged_in: false,
                    message: "waiting for Douyin App QR scan confirmation".to_owned(),
                    expires_at: None,
                });
            }
            return Err(map_cli_error(&payload, err_msg));
        }
        let data = payload.get("data").and_then(Value::as_object);
        let status = data
            .and_then(|d| string_field(d, "status"))
            .unwrap_or_else(|| "pending".to_owned());
        let logged_in = data
            .and_then(|d| d.get("logged_in"))
            .and_then(Value::as_bool)
            .unwrap_or(status == "success");
        let expires_at = data.and_then(|d| string_field(d, "expires_at"));
        let message = if logged_in {
            "Douyin login completed".to_owned()
        } else if status == "expired" {
            "Douyin QR code expired".to_owned()
        } else {
            "waiting for Douyin App QR scan confirmation".to_owned()
        };
        Ok(DouyinAuthPollResult {
            platform: "douyin".to_owned(),
            status,
            logged_in,
            message,
            expires_at,
        })
    }

    pub async fn wait_for_login(
        &self,
        interval: Duration,
        timeout: Duration,
    ) -> Result<DouyinAuthPollResult> {
        let started = Instant::now();
        let interval = if interval.is_zero() {
            Duration::from_millis(50)
        } else {
            interval
        };
        loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            let poll_timeout = COMMAND_TIMEOUT.min(remaining.max(Duration::from_millis(100)));
            let result = self.poll_session_with_timeout(poll_timeout).await?;
            if result.logged_in {
                return Ok(result);
            }
            if result.status == "expired" || result.status == "failed" {
                return Err(AppError::new(
                    "auth.expired",
                    "douyin QR login session expired; create a new QR session",
                    false,
                ));
            }
            if started.elapsed() >= timeout {
                return Err(AppError::new(
                    "auth.timeout",
                    "timed out waiting for Douyin QR login confirmation",
                    true,
                ));
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            sleep(interval.min(remaining)).await;
        }
    }

    pub async fn logout(&self) -> Result<DouyinLogoutResult> {
        let payload = self
            .run_json_once(&["auth", "logout"], COMMAND_TIMEOUT)
            .await?;
        ensure_ok(&payload, "douyin logout")?;
        Ok(DouyinLogoutResult {
            platform: "douyin".to_owned(),
            logged_in: false,
            cleared: true,
        })
    }

    pub async fn video_meta(&self, aweme_id: &str) -> Result<DouyinVideoMeta> {
        let aweme_id = validate_numeric_id(aweme_id, "video-id")?;
        let payload = self
            .run_json_with_retry(&["video", "get", "--video-id", aweme_id])
            .await?;
        ensure_ok(&payload, "fetch douyin video metadata")?;
        let Some(video_info) = payload
            .get("data")
            .and_then(|d| d.get("data"))
            .and_then(|d| d.get("VideoInfo"))
            .and_then(Value::as_object)
            .and_then(|map| map.get(aweme_id).or_else(|| map.values().next()))
            .and_then(|v| v.get("ItemInfo"))
            .and_then(Value::as_object)
        else {
            return Ok(DouyinVideoMeta::default());
        };

        let base = video_info.get("BaseInfo").and_then(Value::as_object);
        let title = base.and_then(|b| {
            string_field(b, "Desc")
                .or_else(|| string_field(b, "Caption"))
                .or_else(|| string_field(b, "ItemTitle"))
        });
        let author_open_uid = base.and_then(|b| string_field(b, "OpenUserId"));
        let cover = video_info
            .get("VideoInfo")
            .and_then(|v| v.get("Cover"))
            .and_then(|c| c.get("UrlList"))
            .and_then(Value::as_array)
            .and_then(|urls| urls.iter().filter_map(Value::as_str).next())
            .map(str::to_owned);
        let comment_count = video_info
            .get("StatisticsInfo")
            .and_then(|s| s.get("CommentCountI64"))
            .and_then(Value::as_u64);

        Ok(DouyinVideoMeta {
            title,
            cover,
            author_open_uid,
            comment_count,
        })
    }

    pub async fn scan_comment_images(
        &self,
        aweme_id: &str,
        fallback_author_name: Option<&str>,
        options: &CommentScanOptions,
    ) -> Result<CommentScanOutcome> {
        let aweme_id = validate_numeric_id(aweme_id, "video-id")?;
        let auth_status = self.status().await?;
        if !auth_status.comments_ready {
            return Ok(CommentScanOutcome {
                video_meta: DouyinVideoMeta::default(),
                total_comments: 0,
                scanned_top_comments: 0,
                scanned_reply_threads: 0,
                requires_login: true,
                images: Vec::new(),
                warnings: vec![
                    "douyin-open-cli login required for comment images; run `easydl execute --douyin-auth create --json`"
                        .to_owned(),
                ],
            });
        }

        let mut warnings = Vec::<String>::new();
        let video_meta = match self.video_meta(aweme_id).await {
            Ok(meta) => meta,
            Err(_) => {
                if options.author_only
                    && fallback_author_name
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .is_none()
                {
                    warnings.push(
                        "failed to fetch video author metadata; --author-only matching may omit author comments"
                            .to_owned(),
                    );
                }
                DouyinVideoMeta::default()
            }
        };
        let author_open_uid = video_meta.author_open_uid.clone();

        let max_pages = options.max_pages.max(1);
        let mut cursor = "0".to_owned();
        let mut top_comments = Vec::<RawComment>::new();
        let mut seen_cids = HashSet::<String>::new();
        let mut total_comments = video_meta.comment_count.unwrap_or(0);
        let mut hit_page_limit = false;

        for page in 0..max_pages {
            let response = match self
                .fetch_comment_page(aweme_id, DEFAULT_PAGE_SIZE, &cursor)
                .await
            {
                Ok(page_data) => page_data,
                Err(error) if error.info.code == "auth.required" => {
                    return Ok(CommentScanOutcome {
                        video_meta,
                        total_comments,
                        scanned_top_comments: top_comments.len(),
                        scanned_reply_threads: 0,
                        requires_login: true,
                        images: Vec::new(),
                        warnings: vec![
                            "douyin-open-cli authorization expired or missing scope; run `easydl execute --douyin-auth create --json`"
                                .to_owned(),
                        ],
                    });
                }
                Err(error) => return Err(error),
            };

            if response.total > total_comments {
                total_comments = response.total;
            }
            let page_count = response.comments.len();
            for comment in response.comments {
                if !comment.cid.is_empty() && seen_cids.insert(comment.cid.clone()) {
                    top_comments.push(comment);
                }
            }
            let Some(next_cursor) = response
                .cursor
                .as_deref()
                .and_then(|value| validate_page_token(value).ok())
                .map(str::to_owned)
            else {
                break;
            };
            if !response.has_more || page_count == 0 || next_cursor == cursor {
                break;
            }
            cursor = next_cursor;
            if page + 1 == max_pages {
                hit_page_limit = true;
            }
        }

        if hit_page_limit {
            warnings.push(format!(
                "reached --max-comment-pages limit ({max_pages}); scanned {} top-level comments",
                top_comments.len()
            ));
        }

        let mut collected = Vec::<DouyinCommentImage>::new();
        let mut seen_uris = HashSet::<String>::new();

        // Collect top-level and any inline reply images (strictly ignoring stickers).
        for comment in &top_comments {
            collect_comment_images(
                comment,
                None,
                false,
                author_open_uid.as_deref(),
                fallback_author_name,
                options.author_only,
                &mut seen_uris,
                &mut collected,
            );
            for inline_reply in &comment.inline_replies {
                collect_comment_images(
                    inline_reply,
                    Some(comment.cid.as_str()),
                    true,
                    author_open_uid.as_deref(),
                    fallback_author_name,
                    options.author_only,
                    &mut seen_uris,
                    &mut collected,
                );
            }
        }

        // Select reply threads to scan according to mode.
        let reply_candidates = select_reply_candidates(&top_comments, options);
        let skipped_threads = match options.mode {
            CommentScanMode::Top => 0,
            CommentScanMode::Smart | CommentScanMode::All => {
                top_comments.len().saturating_sub(reply_candidates.len())
            }
        };
        if skipped_threads > 0 {
            warnings.push(format!(
                "scanned {} prioritized reply threads ({} lower-priority threads skipped; increase --max-reply-threads to scan more)",
                reply_candidates.len(),
                skipped_threads
            ));
        }

        let concurrency = options.reply_concurrency.clamp(1, 8);
        let scanned_reply_threads = reply_candidates.len();
        if !reply_candidates.is_empty() {
            let reply_results: Vec<(String, Result<Vec<RawComment>>)> =
                stream::iter(reply_candidates.into_iter().map(|cid| {
                    let aweme_id = aweme_id.to_owned();
                    async move {
                        let replies = self.fetch_all_replies(&aweme_id, &cid).await;
                        (cid, replies)
                    }
                }))
                .buffer_unordered(concurrency)
                .collect()
                .await;

            let mut reply_failures = 0usize;
            for (parent_cid, result) in reply_results {
                match result {
                    Ok(replies) => {
                        for reply in &replies {
                            collect_comment_images(
                                reply,
                                Some(parent_cid.as_str()),
                                true,
                                author_open_uid.as_deref(),
                                fallback_author_name,
                                options.author_only,
                                &mut seen_uris,
                                &mut collected,
                            );
                        }
                    }
                    Err(error) if error.info.code == "auth.required" => {
                        return Ok(CommentScanOutcome {
                            video_meta,
                            total_comments,
                            scanned_top_comments: top_comments.len(),
                            scanned_reply_threads,
                            requires_login: true,
                            images: Vec::new(),
                            warnings: vec![
                                "douyin-open-cli authorization expired while scanning replies; run `easydl execute --douyin-auth create --json`"
                                    .to_owned(),
                            ],
                        });
                    }
                    Err(_) => {
                        reply_failures += 1;
                    }
                }
            }
            if reply_failures > 0 {
                warnings.push(format!(
                    "{reply_failures} reply threads failed to load and were skipped"
                ));
            }
        }

        // Deterministic priority ordering: author images first, then likes desc, then comment_id asc.
        collected.sort_by(|a, b| {
            b.is_author
                .cmp(&a.is_author)
                .then_with(|| b.digg_count.cmp(&a.digg_count))
                .then_with(|| a.comment_id.cmp(&b.comment_id))
        });

        Ok(CommentScanOutcome {
            video_meta,
            total_comments,
            scanned_top_comments: top_comments.len(),
            scanned_reply_threads,
            requires_login: false,
            images: collected,
            warnings,
        })
    }

    async fn fetch_comment_page(
        &self,
        aweme_id: &str,
        page_size: usize,
        cursor: &str,
    ) -> Result<CommentPage> {
        let aweme_id = validate_numeric_id(aweme_id, "video-id")?;
        let cursor = validate_page_token(cursor)?;
        let size_str = page_size.to_string();
        let payload = self
            .run_json_with_retry(&[
                "comment",
                "list",
                "--video-id",
                aweme_id,
                "--page-size",
                &size_str,
                "--page-token",
                cursor,
            ])
            .await?;
        parse_comment_page(&payload, "fetch douyin comments")
    }

    async fn fetch_all_replies(&self, aweme_id: &str, comment_id: &str) -> Result<Vec<RawComment>> {
        let aweme_id = validate_numeric_id(aweme_id, "video-id")?;
        let comment_id = validate_numeric_id(comment_id, "comment-id")?;
        let mut cursor = "0".to_owned();
        let mut replies = Vec::new();
        let mut seen = HashSet::new();
        for _ in 0..10 {
            let size_str = DEFAULT_PAGE_SIZE.to_string();
            let payload = self
                .run_json_with_retry(&[
                    "comment",
                    "reply-list",
                    "--video-id",
                    aweme_id,
                    "--comment-id",
                    comment_id,
                    "--page-size",
                    &size_str,
                    "--page-token",
                    &cursor,
                ])
                .await?;
            let page = parse_comment_page(&payload, "fetch douyin comment replies")?;
            let count = page.comments.len();
            for reply in page.comments {
                if !reply.cid.is_empty() && seen.insert(reply.cid.clone()) {
                    replies.push(reply);
                }
            }
            let Some(next_cursor) = page
                .cursor
                .as_deref()
                .and_then(|value| validate_page_token(value).ok())
                .map(str::to_owned)
            else {
                break;
            };
            if !page.has_more || count == 0 || next_cursor == cursor {
                break;
            }
            cursor = next_cursor;
        }
        Ok(replies)
    }

    async fn run_json_with_retry(&self, args: &[&str]) -> Result<Value> {
        let mut last_payload: Option<Value> = None;
        let mut last_err: Option<AppError> = None;
        for attempt in 0..3 {
            match self.run_json_once(args, COMMAND_TIMEOUT).await {
                Ok(payload) => {
                    if is_transient_cli_payload(&payload) && attempt < 2 {
                        last_payload = Some(payload);
                        sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
                        continue;
                    }
                    return Ok(payload);
                }
                Err(error) => {
                    if error.info.retryable && attempt < 2 {
                        last_err = Some(error);
                        sleep(Duration::from_millis(500 * (attempt as u64 + 1))).await;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
        if let Some(payload) = last_payload {
            return Ok(payload);
        }
        Err(last_err.unwrap_or_else(|| {
            AppError::new("douyin_cli.failed", "douyin-open-cli command failed", true)
        }))
    }

    async fn run_json_once(&self, args: &[&str], timeout: Duration) -> Result<Value> {
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if env::var_os("METRICS_LOG_LEVEL").is_none() {
            command.env("METRICS_LOG_LEVEL", "none");
        }
        if let Some(proxy) = self
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            command.env("HTTPS_PROXY", proxy).env("HTTP_PROXY", proxy);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = command.spawn().map_err(|error| {
            let code = if error.kind() == io::ErrorKind::NotFound {
                "douyin_cli.not_found"
            } else {
                "douyin_cli.start_failed"
            };
            AppError::new(
                code,
                if error.kind() == io::ErrorKind::NotFound {
                    "douyin-open-cli executable was not found"
                } else {
                    "failed to start douyin-open-cli"
                },
                false,
            )
            .with_context("path", self.binary.to_string_lossy().to_string())
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let mut stdout_task = stdout.map(|mut reader| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = vec![0_u8; 8192];
                loop {
                    let read = reader.read(&mut chunk).await.map_err(StdoutReadError::Io)?;
                    if read == 0 {
                        break;
                    }
                    if buf.len().saturating_add(read) > STDOUT_LIMIT {
                        return Err(StdoutReadError::TooLarge);
                    }
                    buf.extend_from_slice(&chunk[..read]);
                }
                Ok::<_, StdoutReadError>(String::from_utf8_lossy(&buf).into_owned())
            })
        });
        let mut stderr_task = stderr.map(|stderr| tokio::spawn(collect_stderr(stderr)));

        let wait_result = tokio::time::timeout(timeout, async {
            let stdout_text = match stdout_task.as_mut() {
                Some(task) => match task.await {
                    Ok(Ok(text)) => text,
                    Ok(Err(StdoutReadError::TooLarge)) => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return Err(AppError::new(
                            "douyin_cli.output_too_large",
                            "douyin-open-cli stdout exceeded size limit",
                            false,
                        ));
                    }
                    Ok(Err(StdoutReadError::Io(error))) => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return Err(AppError::new(
                            "douyin_cli.io_failed",
                            format!("failed reading douyin-open-cli stdout: {error}"),
                            false,
                        ));
                    }
                    Err(error) => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return Err(AppError::new(
                            "douyin_cli.io_failed",
                            format!("failed reading douyin-open-cli stdout: {error}"),
                            false,
                        ));
                    }
                },
                None => String::new(),
            };
            stdout_task = None;

            let status = child.wait().await.map_err(|error| {
                AppError::new(
                    "douyin_cli.wait_failed",
                    format!("failed while waiting for douyin-open-cli: {error}"),
                    false,
                )
            })?;

            let stderr_text = match stderr_task.take() {
                Some(task) => task
                    .await
                    .ok()
                    .and_then(std::result::Result::ok)
                    .unwrap_or_default(),
                None => String::new(),
            };
            Ok((status, stdout_text, stderr_text))
        })
        .await;

        let (status, stdout_text, stderr_text) = match wait_result {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                if let Some(task) = stderr_task.take() {
                    task.abort();
                }
                return Err(error);
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                if let Some(task) = stdout_task.take() {
                    task.abort();
                }
                if let Some(task) = stderr_task.take() {
                    task.abort();
                }
                return Err(AppError::new(
                    "douyin_cli.timeout",
                    "douyin-open-cli command timed out",
                    true,
                ));
            }
        };

        if let Some(parsed) = parse_cli_json(&stdout_text) {
            return Ok(parsed);
        }

        if !status.success() {
            let raw_detail = if !stderr_text.is_empty() {
                stderr_text
            } else {
                stdout_text.trim().to_owned()
            };
            let detail = sanitize_cli_diagnostic(&raw_detail);
            return Err(AppError::new(
                "douyin_cli.failed",
                if detail.is_empty() {
                    "douyin-open-cli exited with an error".to_owned()
                } else {
                    format!("douyin-open-cli failed: {detail}")
                },
                false,
            ));
        }

        Err(AppError::new(
            "douyin_cli.invalid_response",
            "douyin-open-cli did not emit valid JSON output",
            false,
        ))
    }
}

enum StdoutReadError {
    TooLarge,
    Io(io::Error),
}

pub async fn locate_douyin_cli(configured: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = configured.filter(|p| !p.as_os_str().is_empty()) {
        if let Some(found) = resolve_executable(path).await {
            return Ok(found);
        }
        return Err(AppError::new(
            "douyin_cli.not_found",
            "configured douyin-open-cli executable was not found",
            false,
        )
        .with_context("path", path.to_string_lossy().to_string()));
    }

    if let Some(found) = resolve_executable(Path::new(DEFAULT_BINARY_NAME)).await {
        return Ok(found);
    }

    for candidate in default_install_candidates() {
        if let Some(found) = resolve_executable(&candidate).await {
            return Ok(found);
        }
    }

    Err(AppError::new(
        "douyin_cli.not_found",
        "douyin-open-cli was not found; install Douyin Open CLI or configure --douyin-cli / EASYDL_DOUYIN_CLI",
        false,
    ))
}

fn default_install_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(windows)]
    {
        if let Some(local_app_data) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            candidates.push(
                PathBuf::from(local_app_data)
                    .join("douyin-open-cli")
                    .join("bin")
                    .join("douyin-open-cli.exe"),
            );
        }
        if let Some(home) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            candidates.push(
                PathBuf::from(home)
                    .join(".local")
                    .join("bin")
                    .join("douyin-open-cli.exe"),
            );
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
            candidates.push(
                PathBuf::from(home)
                    .join(".local")
                    .join("bin")
                    .join(DEFAULT_BINARY_NAME),
            );
        }
        candidates.push(PathBuf::from("/usr/local/bin").join(DEFAULT_BINARY_NAME));
        candidates.push(PathBuf::from("/opt/homebrew/bin").join(DEFAULT_BINARY_NAME));
    }
    candidates
}

async fn resolve_executable(candidate: &Path) -> Option<PathBuf> {
    if candidate.components().count() > 1 {
        return file_with_pathext(candidate, true).await;
    }
    let path_env = env::var_os("PATH")?;
    for directory in env::split_paths(&path_env) {
        if let Some(found) = file_with_pathext(&directory.join(candidate), true).await {
            return Some(found);
        }
    }
    None
}

async fn file_with_pathext(candidate: &Path, require_executable: bool) -> Option<PathBuf> {
    if is_usable_file(candidate, require_executable).await {
        return Some(candidate.to_path_buf());
    }
    #[cfg(windows)]
    if candidate.extension().is_none() {
        let pathext = env::var_os("PATHEXT")
            .unwrap_or_else(|| std::ffi::OsString::from(".COM;.EXE;.BAT;.CMD"));
        for ext in pathext.to_string_lossy().split(';') {
            let ext = ext.trim();
            if ext.is_empty() {
                continue;
            }
            let mut value = candidate.as_os_str().to_owned();
            value.push(ext);
            let with_ext = PathBuf::from(value);
            if is_usable_file(&with_ext, require_executable).await {
                return Some(with_ext);
            }
        }
    }
    None
}

async fn is_usable_file(path: &Path, require_executable: bool) -> bool {
    let Ok(metadata) = fs::metadata(path).await else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    if require_executable {
        use std::os::unix::fs::PermissionsExt;
        return metadata.permissions().mode() & 0o111 != 0;
    }
    let _ = require_executable;
    true
}

async fn collect_stderr(mut stderr: ChildStderr) -> io::Result<String> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stderr.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        output.extend_from_slice(&buffer[..read]);
        if output.len() > STDERR_LIMIT {
            let trim = output.len() - STDERR_LIMIT;
            output.drain(..trim);
        }
    }
    Ok(String::from_utf8_lossy(&output).trim().to_owned())
}

/// Parses JSON output from douyin-open-cli, handling commands like `auth login --begin`
/// that print human QR lines before the final JSON envelope on stdout.
pub fn parse_cli_json(stdout: &str) -> Option<Value> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && value.is_object()
    {
        return Some(value);
    }
    for line in trimmed.lines().rev() {
        let candidate = line.trim();
        if candidate.starts_with('{')
            && candidate.ends_with('}')
            && let Ok(value) = serde_json::from_str::<Value>(candidate)
            && value.is_object()
        {
            return Some(value);
        }
    }
    if let Some(pos) = trimmed.rfind("\n{")
        && let Ok(value) = serde_json::from_str::<Value>(&trimmed[pos + 1..])
        && value.is_object()
    {
        return Some(value);
    }
    None
}

fn ensure_ok(payload: &Value, action: &str) -> Result<()> {
    if payload.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(());
    }
    Err(map_cli_error(payload, &format!("failed to {action}")))
}

fn map_cli_error(payload: &Value, fallback: &str) -> AppError {
    let err_obj = payload.get("error").and_then(Value::as_object);
    let code = err_obj
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_message = err_obj
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
        .unwrap_or(fallback);
    let message = sanitize_cli_diagnostic(raw_message);
    match code {
        "AUTH_REQUIRED" | "AUTH_REFRESH_FAILED" | "SCOPE_INSUFFICIENT" => {
            AppError::new("auth.required", message, false).with_context("cliCode", code)
        }
        "REQUEST_TIMEOUT" | "REQUEST_CANCELED" => {
            AppError::new("http.timeout", message, true).with_context("cliCode", code)
        }
        "RATE_LIMITED" | "TOO_MANY_REQUESTS" => {
            AppError::new("http.rate_limited", message, true).with_context("cliCode", code)
        }
        _ if raw_message.contains("HTTP 429") => {
            AppError::new("http.rate_limited", message, true).with_context("cliCode", code)
        }
        _ => {
            let retryable = is_transient_http_message(raw_message);
            AppError::new("douyin_cli.failed", message, retryable).with_context("cliCode", code)
        }
    }
}

fn is_transient_cli_payload(payload: &Value) -> bool {
    if payload.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return false;
    }
    let Some(err_obj) = payload.get("error").and_then(Value::as_object) else {
        return false;
    };
    let code = err_obj.get("code").and_then(Value::as_str).unwrap_or("");
    let msg = err_obj.get("message").and_then(Value::as_str).unwrap_or("");
    matches!(
        code,
        "REQUEST_TIMEOUT" | "RATE_LIMITED" | "TOO_MANY_REQUESTS"
    ) || (code == "HTTP_ERROR" && is_transient_http_message(msg))
}

fn is_transient_http_message(message: &str) -> bool {
    message.contains("HTTP 502")
        || message.contains("HTTP 503")
        || message.contains("HTTP 504")
        || message.contains("HTTP 500")
        || message.contains("HTTP 429")
}

#[derive(Debug, Clone)]
struct CommentPage {
    total: u64,
    cursor: Option<String>,
    has_more: bool,
    comments: Vec<RawComment>,
}

#[derive(Debug, Clone)]
struct RawComment {
    cid: String,
    text: String,
    digg_count: u64,
    create_time: Option<i64>,
    user_nickname: Option<String>,
    user_open_uid: Option<String>,
    images: Vec<RawCommentImage>,
    inline_replies: Vec<RawComment>,
}

#[derive(Debug, Clone)]
struct RawCommentImage {
    uri: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    urls: Vec<String>,
}

fn parse_comment_page(payload: &Value, action: &str) -> Result<CommentPage> {
    ensure_ok(payload, action)?;
    let data = payload
        .get("data")
        .and_then(|d| {
            // Standard douyin-open-cli comment wrapper: data.http_responses[0].body.data
            d.get("http_responses")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|resp| resp.get("body"))
                .and_then(|body| body.get("data"))
                .or_else(|| d.get("data"))
                .or(Some(d))
        })
        .and_then(Value::as_object);

    // Check API-level err_no when present in http_responses[0].body
    if let Some(body) = payload
        .get("data")
        .and_then(|d| d.get("http_responses"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|resp| resp.get("body"))
        .and_then(Value::as_object)
    {
        let err_no = body.get("err_no").and_then(Value::as_i64).unwrap_or(0);
        if err_no != 0 {
            let err_msg = string_field(body, "err_msg")
                .map(|msg| sanitize_cli_diagnostic(&msg))
                .unwrap_or_else(|| format!("douyin comment API error {err_no}"));
            let error_code = if err_no == 429 {
                "http.rate_limited"
            } else {
                "platform.remote_error"
            };
            return Err(
                AppError::new(error_code, err_msg, err_no == 429).with_context("errNo", err_no)
            );
        }
    }

    let Some(data) = data else {
        return Ok(CommentPage {
            total: 0,
            cursor: None,
            has_more: false,
            comments: Vec::new(),
        });
    };

    let total = data.get("total").and_then(Value::as_u64).unwrap_or(0);
    let cursor = string_or_int_field(data, "cursor");
    let has_more = match data.get("has_more") {
        Some(Value::Bool(v)) => *v,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    };
    let comments = data
        .get("comments")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(parse_raw_comment).collect())
        .unwrap_or_default();

    Ok(CommentPage {
        total,
        cursor,
        has_more,
        comments,
    })
}

fn parse_raw_comment(value: &Value) -> Option<RawComment> {
    let obj = value.as_object()?;
    let cid = string_or_int_field(obj, "cid")?;
    let text = string_field(obj, "text").unwrap_or_default();
    let digg_count = obj.get("digg_count").and_then(Value::as_u64).unwrap_or(0);
    let create_time = obj.get("create_time").and_then(Value::as_i64);
    let user = obj.get("user").and_then(Value::as_object);
    let user_nickname = user.and_then(|u| string_field(u, "nickname"));
    let user_open_uid = user.and_then(|u| string_field(u, "open_uid"));

    // Only read image_list (strictly exclude stickers).
    let images = obj
        .get("image_list")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_raw_comment_image).collect())
        .unwrap_or_default();

    let inline_replies = obj
        .get("reply_comment")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_raw_comment).collect())
        .unwrap_or_default();

    Some(RawComment {
        cid,
        text,
        digg_count,
        create_time,
        user_nickname,
        user_open_uid,
        images,
        inline_replies,
    })
}

fn parse_raw_comment_image(value: &Value) -> Option<RawCommentImage> {
    let obj = value.as_object()?;
    // Always use origin_url for watermark-free full resolution; never use download_url.
    let origin = obj.get("origin_url").and_then(Value::as_object)?;
    let raw_urls = origin
        .get("url_list")
        .and_then(Value::as_array)
        .map(|arr| {
            crate::platforms::sanitize_media_urls(
                arr.iter().filter_map(Value::as_str).map(str::to_owned),
            )
        })
        .unwrap_or_default();
    let urls = prioritize_image_urls(raw_urls);
    if urls.is_empty() {
        return None;
    }
    Some(RawCommentImage {
        uri: string_field(origin, "uri"),
        width: origin
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 0),
        height: origin
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 0),
        urls,
    })
}

/// Prefer standard image extensions (.jpeg/.jpg/.png/.webp) ahead of .image/.heic while preserving CDN fallbacks.
pub fn prioritize_image_urls(urls: Vec<String>) -> Vec<String> {
    let mut preferred = Vec::new();
    let mut secondary = Vec::new();
    let mut seen = HashSet::new();
    for url in urls {
        if !seen.insert(url.clone()) {
            continue;
        }
        if is_preferred_image_url(&url) {
            preferred.push(url);
        } else {
            secondary.push(url);
        }
    }
    preferred.extend(secondary);
    preferred
}

fn is_preferred_image_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    let path = parsed.path().to_ascii_lowercase();
    path.ends_with(".jpeg")
        || path.ends_with(".jpg")
        || path.ends_with(".png")
        || path.ends_with(".webp")
}

fn select_reply_candidates(
    top_comments: &[RawComment],
    options: &CommentScanOptions,
) -> Vec<String> {
    let valid_comments = top_comments
        .iter()
        .filter(|comment| validate_numeric_id(&comment.cid, "comment-id").is_ok())
        .collect::<Vec<_>>();
    match options.mode {
        CommentScanMode::Top => Vec::new(),
        CommentScanMode::All => {
            let cap = options
                .max_reply_threads
                .unwrap_or(DEFAULT_ALL_MODE_MAX_REPLY_THREADS);
            valid_comments
                .into_iter()
                .take(cap)
                .map(|c| c.cid.clone())
                .collect()
        }
        CommentScanMode::Smart => {
            let cap = options
                .max_reply_threads
                .unwrap_or(DEFAULT_MAX_REPLY_THREADS);
            if valid_comments.len() <= cap {
                return valid_comments.into_iter().map(|c| c.cid.clone()).collect();
            }
            let mut scored = valid_comments
                .into_iter()
                .map(|c| {
                    let has_kw = REPLY_PRIORITY_KEYWORDS.iter().any(|kw| c.text.contains(kw));
                    (has_kw, c.digg_count, c.cid.as_str())
                })
                .collect::<Vec<_>>();
            scored.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.cmp(b.2))
            });
            scored
                .into_iter()
                .take(cap)
                .map(|(_, _, cid)| cid.to_owned())
                .collect()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_comment_images(
    comment: &RawComment,
    parent_cid: Option<&str>,
    is_reply: bool,
    author_open_uid: Option<&str>,
    fallback_author_name: Option<&str>,
    author_only: bool,
    seen_uris: &mut HashSet<String>,
    output: &mut Vec<DouyinCommentImage>,
) {
    if comment.images.is_empty() {
        return;
    }
    let is_author = matches_video_author(comment, author_open_uid, fallback_author_name);
    if author_only && !is_author {
        return;
    }
    let trimmed_text = comment.text.trim();
    let text = (!trimmed_text.is_empty()).then(|| trimmed_text.chars().take(120).collect());

    for img in &comment.images {
        let dedup_key = img
            .uri
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| img.urls[0].clone());
        if !seen_uris.insert(dedup_key) {
            continue;
        }
        let earliest_expires_at = img.urls.iter().filter_map(|u| extract_url_expires(u)).min();
        output.push(DouyinCommentImage {
            comment_id: comment.cid.clone(),
            parent_comment_id: parent_cid.map(str::to_owned),
            is_reply,
            is_author,
            author: comment.user_nickname.clone(),
            text: text.clone(),
            digg_count: comment.digg_count,
            create_time: comment.create_time,
            width: img.width,
            height: img.height,
            uri: img.uri.clone(),
            urls: img.urls.clone(),
            earliest_expires_at,
        });
    }
}

fn matches_video_author(
    comment: &RawComment,
    author_open_uid: Option<&str>,
    fallback_author_name: Option<&str>,
) -> bool {
    if let (Some(target_uid), Some(comment_uid)) = (
        author_open_uid.filter(|s| !s.is_empty()),
        comment.user_open_uid.as_deref().filter(|s| !s.is_empty()),
    ) {
        return target_uid == comment_uid;
    }
    if let (Some(target_name), Some(comment_name)) = (
        fallback_author_name
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        comment
            .user_nickname
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        return target_name == comment_name;
    }
    false
}

fn extract_url_expires(raw: &str) -> Option<OffsetDateTime> {
    let parsed = Url::parse(raw).ok()?;
    for (key, value) in parsed.query_pairs() {
        if key == "x-expires"
            && let Ok(ts) = value.parse::<i64>()
            && let Ok(dt) = OffsetDateTime::from_unix_timestamp(ts)
        {
            return Some(dt);
        }
    }
    None
}

fn string_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn string_or_int_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    match map.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn validate_numeric_id<'a>(value: &'a str, field: &str) -> Result<&'a str> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(AppError::new(
            "douyin_cli.invalid_argument",
            format!("invalid douyin-open-cli {field}"),
            false,
        ));
    }
    Ok(trimmed)
}

fn validate_page_token(value: &str) -> Result<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.starts_with('-')
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '=' | '+' | '/'))
    {
        return Err(AppError::new(
            "douyin_cli.invalid_argument",
            "invalid douyin-open-cli page token",
            false,
        ));
    }
    Ok(trimmed)
}

fn sanitize_cli_diagnostic(raw: &str) -> String {
    static URL_CREDS: OnceLock<Regex> = OnceLock::new();
    static BEARER: OnceLock<Regex> = OnceLock::new();
    static HEADER_SECRET: OnceLock<Regex> = OnceLock::new();
    static TOKEN_PAIR: OnceLock<Regex> = OnceLock::new();

    let redacted = URL_CREDS
        .get_or_init(|| Regex::new(r"://[^/\s:@]+:[^/\s@]*@").expect("valid URL creds regex"))
        .replace_all(raw.trim(), "://***@");
    let redacted = BEARER
        .get_or_init(|| Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").expect("valid bearer"))
        .replace_all(&redacted, "Bearer [REDACTED]");
    let redacted = HEADER_SECRET
        .get_or_init(|| {
            Regex::new(r"(?im)\b(Cookie|Authorization)\s*:\s*[^\r\n]+")
                .expect("valid header secret regex")
        })
        .replace_all(&redacted, "$1: [REDACTED]");
    let redacted = TOKEN_PAIR
        .get_or_init(|| {
            Regex::new(
                r#"(?i)\b(access_token|refresh_token|client_secret|sessionid|sessdata)\s*([=:])\s*"?[^\s",;&}]+"?"#,
            )
            .expect("valid token pair regex")
        })
        .replace_all(&redacted, "$1$2[REDACTED]");

    let text = redacted.trim();
    if text.len() <= MAX_DIAGNOSTIC_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_DIAGNOSTIC_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

pub fn comment_download_headers() -> BTreeMap<String, String> {
    BTreeMap::from([(
        "User-Agent".to_owned(),
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36"
            .to_owned(),
    )])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_trailing_json_after_qr_banner() {
        let stdout = "QR image: /tmp/qr.png\n█████\nOpen the QR image above to scan.\n{\"ok\":true,\"data\":{\"status\":\"pending\",\"qr_image_path\":\"/tmp/qr.png\"}}\n";
        let value = parse_cli_json(stdout).expect("should parse trailing JSON");
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["status"], "pending");
    }

    #[test]
    fn prioritizes_jpeg_over_image_and_ignores_stickers() {
        let comment = serde_json::json!({
            "cid": "1001",
            "text": "求壁纸",
            "digg_count": 12,
            "user": {"nickname": "作者A", "open_uid": "uid_author"},
            "sticker": {
                "animate_url": {"url_list": ["https://p11-sign.douyinpic.com/sticker.webp"]}
            },
            "image_list": [
                {
                    "origin_url": {
                        "width": 2160,
                        "height": 2880,
                        "uri": "tos-cn/abc",
                        "url_list": [
                            "https://p11-sign.douyinpic.com/tos-cn/abc~tplv-7.image?x-expires=1800000000",
                            "https://p5-sign.douyinpic.com/tos-cn/abc~tplv-7.jpeg?x-expires=1800000000"
                        ]
                    },
                    "download_url": {
                        "url_list": [
                            "https://p11-sign.douyinpic.com/tos-cn/abc~watermark.jpeg?sc=watermark"
                        ]
                    }
                }
            ]
        });
        let raw = parse_raw_comment(&comment).expect("should parse comment");
        assert_eq!(raw.images.len(), 1);
        assert!(raw.images[0].urls[0].contains(".jpeg?"));
        assert!(!raw.images[0].urls.iter().any(|u| u.contains("watermark")));
        assert!(!raw.images[0].urls.iter().any(|u| u.contains("sticker")));
    }

    #[test]
    fn validates_cli_arguments_against_flag_injection() {
        assert_eq!(
            validate_numeric_id("7706837708078108415", "video-id").unwrap(),
            "7706837708078108415"
        );
        assert_eq!(
            validate_numeric_id("--help", "video-id")
                .unwrap_err()
                .info
                .code,
            "douyin_cli.invalid_argument"
        );
        assert_eq!(
            validate_numeric_id("123;rm -rf /", "comment-id")
                .unwrap_err()
                .info
                .code,
            "douyin_cli.invalid_argument"
        );
        assert_eq!(validate_page_token("0").unwrap(), "0");
        assert_eq!(
            validate_page_token("opaque_token+123=").unwrap(),
            "opaque_token+123="
        );
        assert_eq!(
            validate_page_token("--inject").unwrap_err().info.code,
            "douyin_cli.invalid_argument"
        );
    }

    #[test]
    fn redacts_secrets_from_cli_diagnostics() {
        let raw = "proxy https://alice:topsecret@proxy.local:8080 failed; Authorization: Bearer eyJhbGciOi.secret\nCookie: SESSDATA=abc123\naccess_token=tok_xyz";
        let sanitized = sanitize_cli_diagnostic(raw);
        assert!(!sanitized.contains("topsecret"));
        assert!(!sanitized.contains("eyJhbGciOi"));
        assert!(!sanitized.contains("abc123"));
        assert!(!sanitized.contains("tok_xyz"));
        assert!(sanitized.contains("://***@proxy.local:8080"));
    }
}
