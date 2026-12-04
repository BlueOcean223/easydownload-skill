use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use regex::Regex;
use reqwest::{header::LOCATION, redirect::Policy};
use serde::Deserialize;
use time::OffsetDateTime;
use url::Url;

use crate::{
    credentials::CredentialStore,
    domain::{
        ArchiveEntry, DownloadPlan, DownloadSource, DownloadTask, ImageChoice, InspectDocument,
        MediaChoices, MediaKind, MediaRequirements, MediaView, OutputSpec, PlanSource,
        QualityChoice, SCHEMA_VERSION,
    },
    errors::{AppError, Result},
    platforms::{
        AlbumOutput, PlanSelection, ResolveOptions, domain_matches, extension_from_media_url,
        extract_url_expiry, read_limited_text, safe_file_stem, sanitize_media_urls,
        validate_redirect_url,
    },
};

const DEFAULT_API_URL: &str = "https://m.gifshow.com/rest/wd/ugH5App/photo/simple/info";
const MOBILE_USER_AGENT: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 16_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.0 Mobile/15E148 Safari/604.1";
const REFERER: &str = "https://v.chenzhongtech.com/";
const MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024;
const MAX_STEM_BYTES: usize = 160;

pub fn matches(input: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(r"(?i)(?:^|//)(?:[^/]+\.)?(?:kuaishou\.(?:com|cn)|kwai\.com|chenzhongtech\.(?:com|cn)|gifshow\.com)(?:[/:?#]|$)")
                .expect("valid kuaishou host regex")
        })
        .is_match(input)
}

pub fn looks_like_bare_photo_id(value: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| Regex::new(r"^[A-Za-z0-9_]{8,32}$").expect("valid photo id regex"))
        .is_match(value)
        && value.bytes().any(|byte| byte.is_ascii_alphabetic())
        && value.bytes().any(|byte| byte.is_ascii_digit())
}

#[derive(Clone)]
pub struct KuaishouResolver {
    client: reqwest::Client,
    api_url: Url,
    credentials: CredentialStore,
    extra_kuaishou_hosts: Vec<String>,
}

impl KuaishouResolver {
    pub fn new(options: ResolveOptions) -> Result<Self> {
        Self::build(options, DEFAULT_API_URL, Vec::new())
    }

    pub fn with_api_url(options: ResolveOptions, api_url: &str) -> Result<Self> {
        let parsed = Url::parse(api_url).map_err(|error| {
            AppError::new(
                "platform.configuration",
                format!("invalid kuaishou API URL: {error}"),
                false,
            )
        })?;
        let extra = parsed
            .host_str()
            .map(|host| vec![host.to_ascii_lowercase()])
            .unwrap_or_default();
        Self::build(options, api_url, extra)
    }

    fn build(
        options: ResolveOptions,
        api_url: &str,
        extra_kuaishou_hosts: Vec<String>,
    ) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .timeout(options.timeout)
            .redirect(Policy::none());
        if let Some(proxy) = options
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            builder = builder.proxy(crate::build_proxy(proxy)?);
        }
        let client = builder
            .build()
            .map_err(|error| AppError::http_request(&error))?;
        let api_url = Url::parse(api_url).map_err(|error| {
            AppError::new(
                "platform.configuration",
                format!("invalid kuaishou API URL: {error}"),
                false,
            )
        })?;
        if !matches!(api_url.scheme(), "http" | "https")
            || api_url.host_str().is_none()
            || !api_url.username().is_empty()
            || api_url.password().is_some()
        {
            return Err(AppError::new(
                "platform.configuration",
                "kuaishou API URL must be an HTTP(S) URL with a host",
                false,
            ));
        }
        let credentials = CredentialStore::new(options.config_dir, options.cookies_path);
        Ok(Self {
            client,
            api_url,
            credentials,
            extra_kuaishou_hosts,
        })
    }

    pub async fn resolve(&self, input: &str) -> Result<KuaishouMedia> {
        let photo_id = self.resolve_photo_id(input).await?;
        let response = self.fetch_photo_info(&photo_id).await?;
        KuaishouMedia::from_response(response, &photo_id)
    }

    async fn resolve_photo_id(&self, input: &str) -> Result<String> {
        let trimmed = input.trim();
        if let Some(url) = self.extract_kuaishou_url(trimmed) {
            if let Some(photo_id) = extract_photo_id(url.as_str()) {
                return Ok(photo_id);
            }
            return self.follow_short_link(url).await;
        }
        if looks_like_bare_photo_id(trimmed) {
            return Ok(trimmed.to_owned());
        }
        if extract_any_url(trimmed).is_some() {
            return Err(AppError::new(
                "input.invalid_host",
                "invalid kuaishou URL host",
                false,
            ));
        }
        if let Some(photo_id) = extract_photo_id(trimmed) {
            return Ok(photo_id);
        }
        Err(AppError::new(
            "input.url_not_found",
            "no kuaishou URL found in input",
            false,
        ))
    }

    async fn follow_short_link(&self, mut current: Url) -> Result<String> {
        for _ in 0..6 {
            let host = current
                .host_str()
                .map(str::to_ascii_lowercase)
                .ok_or_else(|| AppError::new("input.invalid_url", "invalid URL host", false))?;
            if !self.is_kuaishou_host(&host) {
                return Err(AppError::new(
                    "input.invalid_host",
                    "invalid kuaishou URL host",
                    false,
                )
                .with_context("host", host));
            }
            let mut request = self
                .client
                .get(current.clone())
                .header("User-Agent", MOBILE_USER_AGENT)
                .header("Referer", REFERER);
            if self.can_attach_explicit_cookie(&current)
                && let Some(cookie) = self
                    .credentials
                    .explicit_cookie_header_for(&current)
                    .await?
            {
                request = request.header("Cookie", cookie);
            }
            let response = request
                .send()
                .await
                .map_err(|error| AppError::http_request(&error))?;
            if let Some(photo_id) = extract_photo_id(response.url().as_str()) {
                return Ok(photo_id);
            }
            if response.status().is_redirection()
                && let Some(location) = response.headers().get(LOCATION)
            {
                let location = location.to_str().map_err(|_| {
                    AppError::new(
                        "platform.invalid_response",
                        "kuaishou redirect contains an invalid Location header",
                        false,
                    )
                })?;
                let next = validate_redirect_url(response.url(), location, "kuaishou")?;
                let next_host = next
                    .host_str()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if !self.is_kuaishou_host(&next_host) {
                    return Err(AppError::new(
                        "input.invalid_host",
                        "kuaishou redirect target host is not allowed",
                        false,
                    )
                    .with_context("host", next_host));
                }
                current = next;
                if let Some(photo_id) = extract_photo_id(current.as_str()) {
                    return Ok(photo_id);
                }
                continue;
            }
            if !response.status().is_success() {
                return Err(AppError::http_status(response.status()));
            }
            break;
        }

        extract_photo_id(current.as_str()).ok_or_else(|| {
            AppError::new(
                "platform.identifier_not_found",
                "kuaishou photoId not found",
                false,
            )
        })
    }

    async fn fetch_photo_info(&self, photo_id: &str) -> Result<KuaishouApiResponse> {
        let mut request = self
            .client
            .post(self.api_url.clone())
            .header("User-Agent", MOBILE_USER_AGENT)
            .header("Referer", REFERER)
            .header("Content-Type", "application/json");
        if self.can_attach_explicit_cookie(&self.api_url)
            && let Some(cookie) = self
                .credentials
                .explicit_cookie_header_for(&self.api_url)
                .await?
        {
            request = request.header("Cookie", cookie);
        }
        let response = request
            .json(&serde_json::json!({
                "photoId": photo_id,
                "subBiz": "BROWSE_SLIDE_PHOTO",
                "kpn": "KUAISHOU"
            }))
            .send()
            .await
            .map_err(|error| AppError::http_request(&error))?;
        if !response.status().is_success() {
            return Err(AppError::http_status(response.status()));
        }
        let body = read_limited_text(response, MAX_RESPONSE_BYTES).await?;
        let data: KuaishouApiResponse = serde_json::from_str(&body).map_err(|error| {
            AppError::new(
                "platform.invalid_response",
                format!("invalid kuaishou API JSON: {error}"),
                false,
            )
        })?;
        if data.result.is_some_and(|result| result != 1) {
            return Err(AppError::new(
                "platform.api_error",
                data.message.as_deref().map_or_else(
                    || "kuaishou API returned an error".to_owned(),
                    str::to_owned,
                ),
                false,
            )
            .with_context("result", data.result.unwrap_or_default()));
        }
        if data.photo.is_none() {
            return Err(AppError::new(
                "platform.invalid_response",
                "kuaishou API response is missing photo",
                false,
            ));
        }
        Ok(data)
    }

    fn extract_kuaishou_url(&self, input: &str) -> Option<Url> {
        if let Ok(url) = Url::parse(trim_url(input))
            && matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url
                .host_str()
                .is_some_and(|host| self.is_kuaishou_host(&host.to_ascii_lowercase()))
        {
            return Some(url);
        }
        url_regex().find_iter(input).find_map(|candidate| {
            let url = Url::parse(trim_url(candidate.as_str())).ok()?;
            (matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url
                    .host_str()
                    .is_some_and(|host| self.is_kuaishou_host(&host.to_ascii_lowercase())))
            .then_some(url)
        })
    }

    fn is_kuaishou_host(&self, host: &str) -> bool {
        domain_matches(host, "kuaishou.com")
            || domain_matches(host, "kuaishou.cn")
            || domain_matches(host, "kwai.com")
            || domain_matches(host, "chenzhongtech.com")
            || domain_matches(host, "chenzhongtech.cn")
            || domain_matches(host, "gifshow.com")
            || self
                .extra_kuaishou_hosts
                .iter()
                .any(|allowed| host == allowed)
    }

    fn can_attach_explicit_cookie(&self, url: &Url) -> bool {
        url.scheme() == "https"
            || url.host_str().is_some_and(|host| {
                self.extra_kuaishou_hosts
                    .iter()
                    .any(|allowed| host.eq_ignore_ascii_case(allowed))
            })
    }
}

#[derive(Debug, Clone)]
pub struct KuaishouMedia {
    id: String,
    title: String,
    author: Option<String>,
    cover: Option<String>,
    kind: KuaishouMediaKind,
}

#[derive(Debug, Clone)]
enum KuaishouMediaKind {
    Video {
        streams: Vec<KuaishouStream>,
    },
    SinglePicture {
        image: KuaishouImage,
    },
    Atlas {
        images: Vec<KuaishouImage>,
        music_urls: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct KuaishouImage {
    index: usize,
    urls: Vec<String>,
    width: Option<u32>,
    height: Option<u32>,
}

impl KuaishouMedia {
    fn from_response(response: KuaishouApiResponse, fallback_id: &str) -> Result<Self> {
        let KuaishouApiResponse { photo, atlas, .. } = response;
        let photo = photo.ok_or_else(|| {
            AppError::new(
                "platform.invalid_response",
                "kuaishou API response is missing photo",
                false,
            )
        })?;
        let id = photo
            .photo_id
            .clone()
            .unwrap_or_else(|| fallback_id.to_owned());
        let title = photo
            .caption
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| id.clone());
        let cover_urls = sanitized_kuaishou_urls(photo.cover_urls.as_deref());
        let cover = cover_urls.first().cloned();
        let photo_type = photo.photo_type.as_deref().unwrap_or("unknown").to_owned();
        let kind = match photo_type.as_str() {
            "VIDEO" | "PAY_COURSE_VIDEO" | "SPHERICAL_VIDEO" => {
                let mut streams = build_video_streams(&photo)?;
                streams.sort_by(|a, b| {
                    b.height
                        .unwrap_or_default()
                        .cmp(&a.height.unwrap_or_default())
                        .then_with(|| {
                            b.width
                                .unwrap_or_default()
                                .cmp(&a.width.unwrap_or_default())
                        })
                        .then_with(|| b.size.unwrap_or_default().cmp(&a.size.unwrap_or_default()))
                });
                KuaishouMediaKind::Video { streams }
            }
            "SINGLE_PICTURE" => {
                if cover_urls.is_empty() {
                    return Err(AppError::new(
                        "platform.no_images",
                        "kuaishou single picture has no cover URL",
                        false,
                    ));
                }
                KuaishouMediaKind::SinglePicture {
                    image: KuaishouImage {
                        index: 0,
                        urls: cover_urls,
                        width: None,
                        height: None,
                    },
                }
            }
            "HORIZONTAL_ATLAS" | "VERTICAL_ATLAS" => KuaishouMediaKind::Atlas {
                images: build_atlas_images(atlas.as_ref())?,
                music_urls: build_music_urls(atlas.as_ref())?,
            },
            _ => {
                return Err(AppError::new(
                    "platform.unsupported_media",
                    format!("unsupported kuaishou media type: {photo_type}"),
                    false,
                )
                .with_context("photoType", photo_type));
            }
        };

        Ok(Self {
            id,
            title,
            author: photo.user_name,
            cover,
            kind,
        })
    }

    pub fn inspect(&self) -> InspectDocument {
        let (media_kind, qualities, images) = match &self.kind {
            KuaishouMediaKind::Video { streams } => (
                MediaKind::Video,
                streams
                    .iter()
                    .enumerate()
                    .map(|(index, stream)| QualityChoice {
                        id: stream.id.clone(),
                        label: stream.label.clone(),
                        recommended: index == 0,
                        width: stream.width,
                        height: stream.height,
                        size: stream.size,
                    })
                    .collect(),
                Vec::new(),
            ),
            KuaishouMediaKind::SinglePicture { image } => {
                (MediaKind::Album, Vec::new(), vec![image_choice(image)])
            }
            KuaishouMediaKind::Atlas { images, .. } => (
                MediaKind::Album,
                Vec::new(),
                images.iter().map(image_choice).collect(),
            ),
        };
        InspectDocument {
            schema_version: SCHEMA_VERSION,
            platform: "kuaishou".to_owned(),
            media: MediaView {
                id: self.id.clone(),
                kind: media_kind,
                title: self.title.clone(),
                author: self.author.clone(),
                cover: self.cover.clone(),
            },
            choices: MediaChoices {
                qualities,
                parts: Vec::new(),
                images,
            },
            requirements: MediaRequirements {
                login: false,
                ffmpeg: false,
            },
            warnings: Vec::new(),
        }
    }

    pub fn create_plan(&self, selection: &PlanSelection) -> Result<DownloadPlan> {
        let now = OffsetDateTime::now_utc();
        let tasks = match &self.kind {
            KuaishouMediaKind::Video { streams } => {
                vec![self.create_video_task(streams, selection)?]
            }
            KuaishouMediaKind::SinglePicture { image } => {
                let selected =
                    select_images(std::slice::from_ref(image), selection.images.as_deref())?;
                let image = selected[0];
                let relative_path = selection.output.clone().unwrap_or_else(|| {
                    format!(
                        "{}.{}",
                        safe_file_stem(&self.title, &self.id, MAX_STEM_BYTES),
                        extension_from_media_url(&image.urls[0], "jpg")
                    )
                });
                vec![file_task(self.id.clone(), &image.urls, relative_path)]
            }
            KuaishouMediaKind::Atlas { images, music_urls } => {
                self.create_atlas_tasks(images, music_urls, selection)?
            }
        };
        let expires_at = earliest_task_expiry(&tasks, now);
        let plan = DownloadPlan {
            schema_version: SCHEMA_VERSION,
            created_at: now,
            expires_at,
            source: PlanSource {
                platform: "kuaishou".to_owned(),
                media_id: self.id.clone(),
            },
            tasks,
        };
        plan.validate()?;
        Ok(plan)
    }

    fn create_video_task(
        &self,
        streams: &[KuaishouStream],
        selection: &PlanSelection,
    ) -> Result<DownloadTask> {
        let stream = pick_stream(streams, selection.quality.as_deref().unwrap_or("best"))?;
        let relative_path = selection.output.clone().unwrap_or_else(|| {
            format!(
                "{}.{}",
                safe_file_stem(&self.title, &self.id, MAX_STEM_BYTES),
                extension_from_media_url(&stream.url, "mp4")
            )
        });
        Ok(DownloadTask::File {
            id: self.id.clone(),
            sources: download_sources(&stream.url, &stream.backup_urls),
            output: OutputSpec { relative_path },
        })
    }

    fn create_atlas_tasks(
        &self,
        images: &[KuaishouImage],
        music_urls: &[String],
        selection: &PlanSelection,
    ) -> Result<Vec<DownloadTask>> {
        let selected = select_images(images, selection.images.as_deref())?;
        match selection.album_output {
            AlbumOutput::Zip => {
                let mut entries = selected
                    .iter()
                    .map(|image| ArchiveEntry {
                        id: format!("image-{}", image.index + 1),
                        path: image_filename(image),
                        sources: download_sources_slice(&image.urls),
                    })
                    .collect::<Vec<_>>();
                if let Some(first_music) = music_urls.first() {
                    entries.push(ArchiveEntry {
                        id: "music".to_owned(),
                        path: format!("music.{}", extension_from_media_url(first_music, "m4a")),
                        sources: download_sources_slice(music_urls),
                    });
                }
                let relative_path = selection.output.clone().unwrap_or_else(|| {
                    format!(
                        "{}.zip",
                        safe_file_stem(&self.title, &self.id, MAX_STEM_BYTES)
                    )
                });
                Ok(vec![DownloadTask::Archive {
                    id: self.id.clone(),
                    entries,
                    output: OutputSpec { relative_path },
                }])
            }
            AlbumOutput::Directory => {
                let directory = selection
                    .output
                    .clone()
                    .unwrap_or_else(|| safe_file_stem(&self.title, &self.id, MAX_STEM_BYTES));
                let mut tasks = selected
                    .iter()
                    .map(|image| {
                        file_task(
                            format!("{}:image-{}", self.id, image.index + 1),
                            &image.urls,
                            format!("{directory}/{}", image_filename(image)),
                        )
                    })
                    .collect::<Vec<_>>();
                if let Some(first_music) = music_urls.first() {
                    tasks.push(file_task(
                        format!("{}:music", self.id),
                        music_urls,
                        format!(
                            "{directory}/music.{}",
                            extension_from_media_url(first_music, "m4a")
                        ),
                    ));
                }
                Ok(tasks)
            }
        }
    }
}

#[derive(Debug, Clone)]
struct KuaishouStream {
    id: String,
    quality: String,
    label: String,
    width: Option<u32>,
    height: Option<u32>,
    size: Option<u64>,
    url: String,
    backup_urls: Vec<String>,
}

fn pick_stream<'a>(streams: &'a [KuaishouStream], quality: &str) -> Result<&'a KuaishouStream> {
    let wanted = quality.trim().to_ascii_lowercase();
    if wanted.is_empty() || wanted == "best" {
        return streams.first().ok_or_else(no_stream_error);
    }
    streams
        .iter()
        .find(|stream| stream.id.eq_ignore_ascii_case(&wanted))
        .or_else(|| {
            streams
                .iter()
                .find(|stream| stream.quality.eq_ignore_ascii_case(&wanted))
        })
        .or_else(|| {
            streams
                .iter()
                .find(|stream| stream.label.to_ascii_lowercase().contains(&wanted))
        })
        .ok_or_else(|| {
            AppError::new(
                "selection.quality_not_found",
                format!(
                    "kuaishou quality not found: {quality}; available: {}",
                    streams
                        .iter()
                        .map(|stream| stream.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                false,
            )
        })
}

fn image_choice(image: &KuaishouImage) -> ImageChoice {
    ImageChoice {
        id: format!("image-{}", image.index + 1),
        index: (image.index + 1) as u32,
        width: image.width,
        height: image.height,
        ..ImageChoice::default()
    }
}

fn select_images<'a>(
    images: &'a [KuaishouImage],
    selection: Option<&[u32]>,
) -> Result<Vec<&'a KuaishouImage>> {
    let Some(selection) = selection.filter(|selection| !selection.is_empty()) else {
        return Ok(images.iter().collect());
    };
    let mut indexes = BTreeSet::new();
    for index in selection {
        indexes.insert(*index as usize);
    }
    indexes
        .into_iter()
        .map(|index| {
            images.get(index).ok_or_else(|| {
                AppError::new(
                    "selection.image_out_of_range",
                    format!(
                        "kuaishou image index out of range: {} (total {})",
                        index + 1,
                        images.len()
                    ),
                    false,
                )
                .with_context("requested", index + 1)
                .with_context("total", images.len())
            })
        })
        .collect()
}

fn image_filename(image: &KuaishouImage) -> String {
    format!(
        "{:02}.{}",
        image.index + 1,
        extension_from_media_url(&image.urls[0], "jpg")
    )
}

fn file_task(id: String, urls: &[String], relative_path: String) -> DownloadTask {
    DownloadTask::File {
        id,
        sources: download_sources_slice(urls),
        output: OutputSpec { relative_path },
    }
}

fn download_sources_slice(urls: &[String]) -> Vec<DownloadSource> {
    let headers = download_headers();
    urls.iter()
        .map(|url| DownloadSource {
            url: url.clone(),
            headers: headers.clone(),
            auth_ref: None,
        })
        .collect()
}

fn download_sources(primary: &str, backups: &[String]) -> Vec<DownloadSource> {
    let headers = download_headers();
    std::iter::once(primary)
        .chain(backups.iter().map(String::as_str))
        .map(|url| DownloadSource {
            url: url.to_owned(),
            headers: headers.clone(),
            auth_ref: None,
        })
        .collect()
}

fn build_video_streams(photo: &KuaishouPhoto) -> Result<Vec<KuaishouStream>> {
    let mut streams = Vec::new();
    for set in photo
        .manifest
        .as_ref()
        .and_then(|manifest| manifest.adaptation_set.as_ref())
        .into_iter()
        .flatten()
    {
        for representation in set.representation.iter().flatten() {
            let mut raw_urls = Vec::new();
            if let Some(url) = representation.url.as_ref() {
                raw_urls.push(url.clone());
            }
            if let Some(backups) = representation.backup_url.as_ref() {
                raw_urls.extend(backups.iter().cloned());
            }
            let urls = sanitize_media_urls(raw_urls);
            let Some((url, backup_urls)) = urls.split_first() else {
                continue;
            };
            let quality = representation
                .quality_type
                .clone()
                .unwrap_or_else(|| format!("{}p", representation.height.unwrap_or_default()));
            let id = [
                Some(quality.as_str()),
                representation.video_codec.as_deref(),
            ]
            .into_iter()
            .flatten()
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join("_");
            let id = if id.is_empty() {
                format!("stream_{}", streams.len() + 1)
            } else {
                id
            };
            let label = [
                representation.quality_type.as_deref(),
                representation.video_codec.as_deref(),
            ]
            .into_iter()
            .flatten()
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            streams.push(KuaishouStream {
                id: id.clone(),
                quality,
                label: if label.is_empty() { id } else { label },
                width: representation.width,
                height: representation.height,
                size: representation.file_size,
                url: url.clone(),
                backup_urls: backup_urls.to_vec(),
            });
        }
    }

    if streams.is_empty() {
        let first_cdn = photo
            .main_mv_urls
            .iter()
            .flatten()
            .find_map(|item| item.cdn.as_deref().map(str::trim).filter(|c| !c.is_empty()));
        let urls = sanitized_kuaishou_urls(photo.main_mv_urls.as_deref());
        if let Some((primary, backups)) = urls.split_first() {
            streams.push(KuaishouStream {
                id: "main".to_owned(),
                quality: "main".to_owned(),
                label: first_cdn.map_or_else(
                    || "mainMvUrls".to_owned(),
                    |cdn| format!("mainMvUrls {cdn}"),
                ),
                width: None,
                height: None,
                size: None,
                url: primary.clone(),
                backup_urls: backups.to_vec(),
            });
        }
    }
    if streams.is_empty() {
        return Err(no_stream_error());
    }
    Ok(streams)
}

fn build_atlas_images(atlas: Option<&KuaishouAtlas>) -> Result<Vec<KuaishouImage>> {
    const MAX_ATLAS_IMAGES: usize = 10_000;
    let atlas = atlas.ok_or_else(|| {
        AppError::new(
            "platform.no_images",
            "kuaishou atlas payload is missing",
            false,
        )
    })?;
    let paths = atlas
        .list
        .as_deref()
        .filter(|paths| !paths.is_empty())
        .ok_or_else(|| {
            AppError::new("platform.no_images", "kuaishou atlas has no images", false)
        })?;
    if paths.len() > MAX_ATLAS_IMAGES {
        return Err(AppError::new(
            "platform.resource_limit",
            "kuaishou atlas contains too many images",
            false,
        )
        .with_context("images", paths.len())
        .with_context("maximum", MAX_ATLAS_IMAGES));
    }
    let cdns = atlas
        .cdn_list
        .iter()
        .flatten()
        .filter_map(|item| item.cdn.as_deref())
        .map(str::trim)
        .filter(|cdn| !cdn.is_empty())
        .collect::<Vec<_>>();
    if cdns.is_empty() {
        return Err(AppError::new(
            "platform.no_images",
            "kuaishou atlas has no image CDN",
            false,
        ));
    }

    paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let size = atlas.size.as_deref().and_then(|sizes| sizes.get(index));
            let mut candidate_urls = Vec::with_capacity(cdns.len());
            let mut first_err = None;
            for cdn in &cdns {
                match absolute_cdn_url(cdn, path) {
                    Ok(url) => candidate_urls.push(url),
                    Err(error) => {
                        if first_err.is_none() {
                            first_err = Some(error);
                        }
                    }
                }
            }
            let urls = sanitize_media_urls(candidate_urls);
            if urls.is_empty() {
                return Err(first_err.unwrap_or_else(|| {
                    AppError::new(
                        "platform.invalid_response",
                        "kuaishou atlas contains an invalid media path",
                        false,
                    )
                }));
            }
            Ok(KuaishouImage {
                index,
                urls,
                width: size.and_then(|size| size.w),
                height: size.and_then(|size| size.h),
            })
        })
        .collect()
}

fn build_music_urls(atlas: Option<&KuaishouAtlas>) -> Result<Vec<String>> {
    let Some(atlas) = atlas else {
        return Ok(Vec::new());
    };
    let Some(path) = atlas
        .music
        .as_deref()
        .filter(|path| !path.trim().is_empty())
    else {
        return Ok(Vec::new());
    };
    let cdns = atlas
        .music_cdn_list
        .iter()
        .flatten()
        .filter_map(|item| item.cdn.as_deref())
        .map(str::trim)
        .filter(|cdn| !cdn.is_empty())
        .collect::<Vec<_>>();
    if cdns.is_empty() {
        return Ok(Vec::new());
    }
    let mut candidate_urls = Vec::with_capacity(cdns.len());
    let mut first_err = None;
    for cdn in &cdns {
        match absolute_cdn_url(cdn, path) {
            Ok(url) => candidate_urls.push(url),
            Err(error) => {
                if first_err.is_none() {
                    first_err = Some(error);
                }
            }
        }
    }
    let urls = sanitize_media_urls(candidate_urls);
    if urls.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }
    Ok(urls)
}

fn absolute_cdn_url(cdn: &str, path: &str) -> Result<String> {
    let trimmed_path = path.trim();
    if trimmed_path.is_empty() || trimmed_path.chars().any(char::is_control) {
        return Err(AppError::new(
            "platform.invalid_response",
            "kuaishou atlas contains an invalid media path",
            false,
        ));
    }
    if let Ok(url) = Url::parse(trimmed_path)
        && matches!(url.scheme(), "http" | "https")
    {
        if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
            return Err(AppError::new(
                "platform.invalid_response",
                "kuaishou atlas contains an invalid media URL",
                false,
            ));
        }
        return Ok(url.into());
    }
    if trimmed_path.starts_with("//")
        || trimmed_path.contains('\\')
        || trimmed_path.contains("://")
        || trimmed_path.contains('@')
    {
        return Err(AppError::new(
            "platform.invalid_response",
            "kuaishou atlas contains an invalid media path",
            false,
        ));
    }
    let trimmed_cdn = cdn.trim();
    let base_raw = if trimmed_cdn.starts_with("http://") || trimmed_cdn.starts_with("https://") {
        trimmed_cdn.to_owned()
    } else {
        format!("https://{trimmed_cdn}")
    };
    let base = Url::parse(&base_raw).map_err(|_| {
        AppError::new(
            "platform.invalid_response",
            "kuaishou atlas contains an invalid CDN",
            false,
        )
    })?;
    if !matches!(base.scheme(), "http" | "https")
        || base.host_str().is_none()
        || !base.username().is_empty()
        || base.password().is_some()
    {
        return Err(AppError::new(
            "platform.invalid_response",
            "kuaishou atlas contains an invalid CDN",
            false,
        ));
    }
    let joined = base.join(trimmed_path).map_err(|_| {
        AppError::new(
            "platform.invalid_response",
            "kuaishou atlas contains an invalid media path",
            false,
        )
    })?;
    if joined.origin() != base.origin() {
        return Err(AppError::new(
            "platform.invalid_response",
            "kuaishou atlas media path escaped CDN origin",
            false,
        ));
    }
    Ok(joined.into())
}

fn sanitized_kuaishou_urls(values: Option<&[KuaishouUrl]>) -> Vec<String> {
    sanitize_media_urls(
        values
            .into_iter()
            .flatten()
            .filter_map(|item| item.url.clone()),
    )
}

fn earliest_task_expiry(tasks: &[DownloadTask], now: OffsetDateTime) -> Option<OffsetDateTime> {
    let mut earliest: Option<OffsetDateTime> = None;
    for task in tasks {
        let urls: Vec<&str> = match task {
            DownloadTask::File { sources, .. } => sources.iter().map(|s| s.url.as_str()).collect(),
            DownloadTask::Archive { entries, .. } => entries
                .iter()
                .flat_map(|entry| entry.sources.iter().map(|s| s.url.as_str()))
                .collect(),
            DownloadTask::Mux { tracks, .. } => tracks
                .iter()
                .flat_map(|track| track.sources.iter().map(|s| s.url.as_str()))
                .collect(),
        };
        for url in urls {
            if let Some(exp) = extract_url_expiry(url)
                && exp > now
            {
                earliest = Some(match earliest {
                    Some(current) => current.min(exp),
                    None => exp,
                });
            }
        }
    }
    earliest
}

fn no_stream_error() -> AppError {
    AppError::new(
        "platform.no_streams",
        "kuaishou video has no downloadable stream",
        false,
    )
}

fn extract_photo_id(input: &str) -> Option<String> {
    static DIRECT: OnceLock<Regex> = OnceLock::new();
    let direct = DIRECT.get_or_init(|| {
        Regex::new(r"(?:/fw/photo/|/short-video/)([A-Za-z0-9_]+)")
            .expect("valid direct photo id regex")
    });
    if let Some(value) = direct
        .captures(input)
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().to_owned())
    {
        return Some(value);
    }
    if let Ok(url) = Url::parse(input)
        && let Some(value) = url.query_pairs().find_map(|(key, value)| {
            (key == "photoId" && looks_like_bare_photo_id(&value)).then(|| value.into_owned())
        })
    {
        return Some(value);
    }
    static QUERY: OnceLock<Regex> = OnceLock::new();
    QUERY
        .get_or_init(|| {
            Regex::new(r"[?&]photoId=([A-Za-z0-9_]+)").expect("valid query photo id regex")
        })
        .captures(input)
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().to_owned())
}

fn url_regex() -> &'static Regex {
    static URL_PATTERN: OnceLock<Regex> = OnceLock::new();
    URL_PATTERN.get_or_init(|| {
        Regex::new(r#"https?://[^\s<>'"`，。；、）)】]+"#).expect("valid URL regex")
    })
}

fn extract_any_url(input: &str) -> Option<Url> {
    if let Ok(url) = Url::parse(trim_url(input))
        && matches!(url.scheme(), "http" | "https")
    {
        return Some(url);
    }
    url_regex()
        .find(input)
        .and_then(|value| Url::parse(trim_url(value.as_str())).ok())
}

fn trim_url(value: &str) -> &str {
    value.trim().trim_matches(|ch| {
        matches!(
            ch,
            '"' | '\''
                | '<'
                | '>'
                | '['
                | ']'
                | '{'
                | '}'
                | '('
                | ')'
                | ','
                | '.'
                | '!'
                | '?'
                | ';'
                | ':'
                | '，'
                | '。'
                | '！'
                | '？'
                | '；'
                | '：'
                | '）'
                | '】'
        )
    })
}

fn download_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Referer".to_owned(), REFERER.to_owned()),
        ("User-Agent".to_owned(), MOBILE_USER_AGENT.to_owned()),
    ])
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KuaishouApiResponse {
    result: Option<i64>,
    message: Option<String>,
    photo: Option<KuaishouPhoto>,
    atlas: Option<KuaishouAtlas>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KuaishouPhoto {
    photo_id: Option<String>,
    photo_type: Option<String>,
    caption: Option<String>,
    user_name: Option<String>,
    #[serde(default)]
    cover_urls: Option<Vec<KuaishouUrl>>,
    #[serde(default)]
    main_mv_urls: Option<Vec<KuaishouUrl>>,
    manifest: Option<KuaishouManifest>,
}

#[derive(Debug, Clone, Deserialize)]
struct KuaishouManifest {
    #[serde(rename = "adaptationSet")]
    adaptation_set: Option<Vec<KuaishouAdaptationSet>>,
}

#[derive(Debug, Clone, Deserialize)]
struct KuaishouAdaptationSet {
    representation: Option<Vec<KuaishouRepresentation>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KuaishouRepresentation {
    quality_type: Option<String>,
    video_codec: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    file_size: Option<u64>,
    url: Option<String>,
    backup_url: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KuaishouAtlas {
    cdn_list: Option<Vec<KuaishouUrl>>,
    list: Option<Vec<String>>,
    size: Option<Vec<KuaishouImageSize>>,
    music: Option<String>,
    music_cdn_list: Option<Vec<KuaishouUrl>>,
}

#[derive(Debug, Clone, Deserialize)]
struct KuaishouImageSize {
    w: Option<u32>,
    h: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct KuaishouUrl {
    cdn: Option<String>,
    url: Option<String>,
}
