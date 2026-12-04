pub mod bilibili;
pub mod douyin;
pub mod kuaishou;
pub mod xiaohongshu;

use std::{collections::HashSet, net::IpAddr, path::PathBuf, time::Duration};

use futures_util::StreamExt;
use reqwest::{Response, redirect::Policy};
use time::OffsetDateTime;
use url::Url;

use crate::{
    domain::{DownloadPlan, InspectDocument},
    errors::{AppError, Result},
};

use self::{
    bilibili::{BilibiliMedia, BilibiliResolver},
    douyin::{DouyinMedia, DouyinResolver},
    kuaishou::{KuaishouMedia, KuaishouResolver},
    xiaohongshu::{XiaohongshuMedia, XiaohongshuResolver},
};

#[derive(Debug, Clone)]
pub struct ResolveOptions {
    pub proxy: Option<String>,
    pub timeout: Duration,
    pub cookies_path: Option<PathBuf>,
    pub config_dir: PathBuf,
}

impl Default for ResolveOptions {
    fn default() -> Self {
        Self {
            proxy: None,
            timeout: Duration::from_secs(30),
            cookies_path: None,
            config_dir: crate::credentials::default_config_dir(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PlanSelection {
    pub quality: Option<String>,
    pub output: Option<String>,
    pub images: Option<Vec<u32>>,
    pub album_output: AlbumOutput,
    pub part: Option<u32>,
    pub all_parts: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AlbumOutput {
    #[default]
    Zip,
    Directory,
}

#[derive(Debug, Clone)]
pub enum ResolvedMedia {
    Bilibili(Box<BilibiliMedia>),
    Douyin(DouyinMedia),
    Kuaishou(KuaishouMedia),
    Xiaohongshu(XiaohongshuMedia),
}

impl ResolvedMedia {
    pub fn inspect(&self) -> InspectDocument {
        match self {
            Self::Bilibili(media) => media.inspect(),
            Self::Douyin(media) => media.inspect(),
            Self::Kuaishou(media) => media.inspect(),
            Self::Xiaohongshu(media) => media.inspect(),
        }
    }

    pub async fn create_plan(&self, selection: &PlanSelection) -> Result<DownloadPlan> {
        match self {
            Self::Bilibili(media) => media.create_plan(selection).await,
            Self::Douyin(media) => media.create_plan(selection),
            Self::Kuaishou(media) => media.create_plan(selection),
            Self::Xiaohongshu(media) => media.create_plan(selection).await,
        }
    }
}

pub async fn resolve(input: &str, options: ResolveOptions) -> Result<ResolvedMedia> {
    // Pass 1: explicit platform URLs take precedence over bare-ID heuristics so
    // share text containing tokens like `[EP01]` or hex strings next to another
    // platform's URL cannot hijack routing.
    if xiaohongshu::matches_url(input) {
        return Ok(ResolvedMedia::Xiaohongshu(
            XiaohongshuResolver::new(options)?.resolve(input).await?,
        ));
    }
    if douyin::matches_url(input) {
        return Ok(ResolvedMedia::Douyin(
            DouyinResolver::new(options)?.resolve(input).await?,
        ));
    }
    if bilibili::matches_url(input) {
        return Ok(ResolvedMedia::Bilibili(Box::new(
            BilibiliResolver::new(options)?.resolve(input).await?,
        )));
    }
    if kuaishou::matches(input) {
        return Ok(ResolvedMedia::Kuaishou(
            KuaishouResolver::new(options)?.resolve(input).await?,
        ));
    }

    // Pass 2: anchored bare identifiers.
    let trimmed = input.trim();
    if xiaohongshu::looks_like_note_id(trimmed) {
        return Ok(ResolvedMedia::Xiaohongshu(
            XiaohongshuResolver::new(options)?.resolve(input).await?,
        ));
    }
    if douyin::looks_like_aweme_id(trimmed) {
        return Ok(ResolvedMedia::Douyin(
            DouyinResolver::new(options)?.resolve(input).await?,
        ));
    }
    if bilibili::looks_like_bare_id(trimmed) {
        return Ok(ResolvedMedia::Bilibili(Box::new(
            BilibiliResolver::new(options)?.resolve(input).await?,
        )));
    }
    if kuaishou::looks_like_bare_photo_id(trimmed) {
        return Ok(ResolvedMedia::Kuaishou(
            KuaishouResolver::new(options)?.resolve(input).await?,
        ));
    }
    Err(AppError::new(
        "platform.unsupported",
        "could not detect a supported platform from the input",
        false,
    ))
}

pub(crate) fn domain_matches(host: &str, allowed: &str) -> bool {
    host == allowed
        || host
            .strip_suffix(allowed)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

pub(crate) fn is_windows_reserved_stem(value: &str) -> bool {
    let base = value.split_once('.').map_or(value, |(stem, _)| stem);
    let upper = base.trim_end_matches(' ').to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0')
}

fn sanitize_stem_core(value: &str, max_bytes: usize) -> String {
    let mut output = String::new();
    let mut previous_space = false;
    for ch in value.chars() {
        let replacement = if ch.is_control()
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            '_'
        } else if ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if replacement == ' ' {
            if previous_space {
                continue;
            }
            previous_space = true;
        } else {
            previous_space = false;
        }
        if output.len() + replacement.len_utf8() > max_bytes {
            break;
        }
        output.push(replacement);
    }
    output.trim().trim_end_matches([' ', '.']).to_owned()
}

pub(crate) fn safe_file_stem(value: &str, fallback: &str, max_bytes: usize) -> String {
    let limit = max_bytes.max(16);
    let mut output = sanitize_stem_core(value, limit);
    if output.is_empty() {
        output = sanitize_stem_core(fallback, limit);
    }
    if output.is_empty() {
        output = "media".to_owned();
    }
    if is_windows_reserved_stem(&output) {
        if output.len() + 1 > limit {
            while output.len() + 1 > limit && !output.is_empty() {
                output.pop();
            }
        }
        output.push('_');
    }
    output
}

pub(crate) fn sanitize_media_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let parsed = Url::parse(&normalized).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.into())
}

pub(crate) fn sanitize_media_urls(urls: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut output = Vec::new();
    for raw in urls {
        if let Some(clean) = sanitize_media_url(&raw)
            && seen.insert(clean.clone())
        {
            output.push(clean);
        }
    }
    output
}

pub(crate) fn known_media_extension(token: &str) -> Option<&'static str> {
    match token.to_ascii_lowercase().as_str() {
        "webp" => Some("webp"),
        "jpg" => Some("jpg"),
        "jpeg" => Some("jpeg"),
        "png" => Some("png"),
        "gif" => Some("gif"),
        "heic" => Some("heic"),
        "heif" => Some("heif"),
        "avif" => Some("avif"),
        "bmp" => Some("bmp"),
        "mp4" => Some("mp4"),
        "mov" => Some("mov"),
        "m4v" => Some("m4v"),
        "m4a" => Some("m4a"),
        "mp3" => Some("mp3"),
        "aac" => Some("aac"),
        "flac" => Some("flac"),
        "webm" => Some("webm"),
        "mkv" => Some("mkv"),
        "flv" => Some("flv"),
        "ts" => Some("ts"),
        "json" => Some("json"),
        "srt" => Some("srt"),
        "ass" => Some("ass"),
        "vtt" => Some("vtt"),
        _ => None,
    }
}

fn format_hint_from_token_str(value: &str) -> Option<&'static str> {
    value
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .find_map(known_media_extension)
}

fn format_hint_from_url_query(url: &Url) -> Option<&'static str> {
    for (key, value) in url.query_pairs() {
        if key.eq_ignore_ascii_case("format")
            && let Some(ext) = known_media_extension(value.trim())
        {
            return Some(ext);
        }
        let mut tokens = value.split(['/', ',', '|', ';', '=']);
        while let Some(token) = tokens.next() {
            if token.eq_ignore_ascii_case("format")
                && let Some(ext) = tokens.next().and_then(known_media_extension)
            {
                return Some(ext);
            }
        }
    }
    if let Some(raw_query) = url.query() {
        let mut segments = raw_query.split(['&', '/', '=', ',', '|', ';']);
        while let Some(segment) = segments.next() {
            if segment.eq_ignore_ascii_case("format")
                && let Some(ext) = segments.next().and_then(known_media_extension)
            {
                return Some(ext);
            }
        }
    }
    None
}

pub(crate) fn extension_from_media_url(value: &str, fallback: &str) -> String {
    let Ok(url) = Url::parse(value) else {
        return fallback.to_owned();
    };
    let path = url.path();
    let (base_path, directive) = match path.rsplit_once('!') {
        Some((base, directive)) => (base, Some(directive)),
        None => (path, None),
    };
    if let Some(ext) = directive.and_then(format_hint_from_token_str) {
        return ext.to_owned();
    }
    if let Some(ext) = std::path::Path::new(base_path)
        .extension()
        .and_then(|value| value.to_str())
        .and_then(known_media_extension)
    {
        return ext.to_owned();
    }
    if let Some(ext) = format_hint_from_url_query(&url) {
        return ext.to_owned();
    }
    fallback.to_owned()
}

pub(crate) fn extract_js_object_after_marker<'a>(html: &'a str, marker: &str) -> Option<&'a str> {
    let mut fallback = None;
    let mut search_from = 0usize;
    while let Some(offset) = html[search_from..].find(marker) {
        let marker_end = search_from + offset + marker.len();
        search_from = marker_end;
        let rest = &html[marker_end..];
        let trimmed = rest.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
        if let Some(after_eq) = trimmed.strip_prefix('=') {
            let after_eq = after_eq.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
            if after_eq.starts_with('{') {
                let start = html.len() - after_eq.len();
                if let Some(object) = extract_balanced_js_object(html, start) {
                    return Some(object);
                }
            }
        }
        if fallback.is_none()
            && let Some(brace_offset) = rest.find('{')
            && let Some(object) = extract_balanced_js_object(html, marker_end + brace_offset)
        {
            fallback = Some(object);
        }
    }
    fallback
}

fn extract_balanced_js_object(html: &str, start: usize) -> Option<&str> {
    let bytes = html.as_bytes();
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let mut depth = 0_u32;
    let mut quote: Option<u8> = None;
    let mut escape = false;
    for (index, &byte) in bytes.iter().enumerate().skip(start) {
        if let Some(q) = quote {
            if escape {
                escape = false;
            } else if byte == b'\\' {
                escape = true;
            } else if byte == q {
                quote = None;
            }
            continue;
        }
        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&html[start..=index]);
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn validate_redirect_url(current: &Url, location: &str, owner: &str) -> Result<Url> {
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(AppError::new(
            "platform.invalid_response",
            format!("{owner} redirect contains an invalid Location header"),
            false,
        ));
    }
    let next = current.join(trimmed).map_err(|_| {
        AppError::new(
            "platform.invalid_response",
            format!("{owner} redirect contains an invalid URL"),
            false,
        )
    })?;
    if !matches!(next.scheme(), "http" | "https")
        || next.host_str().is_none()
        || !next.username().is_empty()
        || next.password().is_some()
    {
        return Err(AppError::new(
            "platform.invalid_response",
            format!("{owner} redirect target URL is not a valid HTTP(S) URL"),
            false,
        ));
    }
    if current.scheme() == "https" && next.scheme() == "http" {
        return Err(AppError::new(
            "platform.invalid_response",
            format!("{owner} redirect attempted insecure downgrade from https to http"),
            false,
        ));
    }
    Ok(next)
}

fn is_loopback_host(host: &str) -> bool {
    let normalized = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    normalized
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn is_private_or_local_ip_literal(host: &str) -> bool {
    let normalized = host.trim_start_matches('[').trim_end_matches(']');
    let Ok(ip) = normalized.parse::<IpAddr>() else {
        return false;
    };
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return mapped.is_loopback()
                    || mapped.is_private()
                    || mapped.is_link_local()
                    || mapped.is_unspecified()
                    || mapped.is_broadcast()
                    || mapped.is_multicast()
                    || (mapped.octets()[0] == 100 && (mapped.octets()[1] & 0b1100_0000) == 64);
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

pub(crate) fn build_safe_redirect_policy(
    allowed_hosts: Option<Vec<String>>,
    max_hops: usize,
) -> Policy {
    Policy::custom(move |attempt| {
        if attempt.previous().len() >= max_hops {
            return attempt.error("redirect limit exceeded");
        }
        let next = attempt.url();
        if !matches!(next.scheme(), "http" | "https")
            || !next.username().is_empty()
            || next.password().is_some()
        {
            return attempt.error("blocked redirect to unsupported URL scheme or userinfo");
        }
        let Some(next_host) = next.host_str().map(str::to_ascii_lowercase) else {
            return attempt.error("blocked redirect without host");
        };
        if attempt
            .previous()
            .iter()
            .any(|prev| prev.scheme() == "https")
            && next.scheme() == "http"
        {
            return attempt.error("blocked insecure redirect downgrade from https to http");
        }
        let prev_is_loopback = attempt
            .previous()
            .last()
            .and_then(Url::host_str)
            .is_some_and(is_loopback_host);
        if !prev_is_loopback
            && (is_loopback_host(&next_host) || is_private_or_local_ip_literal(&next_host))
        {
            return attempt.error("blocked redirect to loopback or private network address");
        }
        if let Some(ref allowed) = allowed_hosts
            && !allowed
                .iter()
                .any(|domain| domain_matches(&next_host, domain))
        {
            return attempt.error("blocked redirect to untrusted host");
        }
        attempt.follow()
    })
}

pub(crate) fn extract_url_expiry(raw: &str) -> Option<OffsetDateTime> {
    let parsed = Url::parse(raw).ok()?;
    for (key, value) in parsed.query_pairs() {
        let key_lower = key.to_ascii_lowercase();
        if matches!(
            key_lower.as_str(),
            "deadline" | "x-expires" | "expire" | "expires"
        ) && let Ok(ts) = value.trim().parse::<i64>()
            && ts > 1_000_000_000
            && let Ok(dt) = OffsetDateTime::from_unix_timestamp(ts)
        {
            return Some(dt);
        }
    }
    None
}

pub(crate) async fn read_limited_text(response: Response, limit: usize) -> Result<String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(AppError::new(
            "platform.response_too_large",
            "platform response exceeded the configured size limit",
            false,
        )
        .with_context("maximum", limit));
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| AppError::http_request(&error))?;
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(AppError::new(
                "platform.response_too_large",
                "platform response exceeded the configured size limit",
                false,
            )
            .with_context("maximum", limit));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_explicit_platform_url_over_bare_id_tokens() {
        let share =
            "[EP01] 看这个笔记 https://www.xiaohongshu.com/explore/66112233445566778899aabb";
        assert!(xiaohongshu::matches_url(share));
        assert!(!bilibili::matches_url(share));
        assert!(!bilibili::looks_like_bare_id(share));
        assert!(!kuaishou::looks_like_bare_photo_id("password"));
        assert!(kuaishou::looks_like_bare_photo_id("3xvideo123"));
    }

    #[test]
    fn safe_file_stem_bounds_utf8_bytes_and_windows_reserved_names() {
        let long_cjk = "测".repeat(100);
        let bounded = safe_file_stem(&long_cjk, "fallback", 160);
        assert!(bounded.len() <= 160);
        assert!(bounded.is_char_boundary(bounded.len()));

        assert_eq!(safe_file_stem("CON .mp4", "fallback", 80), "CON .mp4_");
        assert_eq!(safe_file_stem("nul", "fallback", 80), "nul_");
        assert_eq!(safe_file_stem("...", "///", 80), "___");
        assert_eq!(safe_file_stem("...", "...", 80), "media");
    }

    #[test]
    fn extension_from_media_url_handles_oss_directives_and_skips_dot_image() {
        assert_eq!(
            extension_from_media_url(
                "https://cdn.example/pic~tplv-7.image?x-expires=1893456000",
                "jpg"
            ),
            "jpg"
        );
        assert_eq!(
            extension_from_media_url(
                "https://cdn.example/photo?x-oss-process=image/format,webp",
                "jpg"
            ),
            "webp"
        );
        assert_eq!(
            extension_from_media_url(
                "https://cdn.example/photo?x-oss-process=image%2Fformat%2Cpng",
                "jpg"
            ),
            "png"
        );
    }

    #[test]
    fn validate_redirect_url_blocks_https_downgrade_and_userinfo() {
        let current = Url::parse("https://v.kuaishou.com/abc").unwrap();
        assert!(validate_redirect_url(&current, "http://v.kuaishou.com/target", "test").is_err());
        assert!(
            validate_redirect_url(&current, "https://user:pass@v.kuaishou.com/target", "test")
                .is_err()
        );
        assert_eq!(
            validate_redirect_url(&current, "/fw/photo/3xvideo123", "test")
                .unwrap()
                .as_str(),
            "https://v.kuaishou.com/fw/photo/3xvideo123"
        );
    }

    #[test]
    fn extract_js_object_skips_earlier_meta_mentions_and_handles_single_quotes() {
        let html = r#"<meta content="window.__INITIAL_STATE__ preview"><script>window.__INITIAL_STATE__ = {'note': {"title": "a } b"}};</script>"#;
        let extracted = extract_js_object_after_marker(html, "window.__INITIAL_STATE__").unwrap();
        assert_eq!(extracted, r#"{'note': {"title": "a } b"}}"#);
    }

    #[tokio::test]
    async fn kuaishou_rejects_untrusted_host_before_request() {
        let resolver = kuaishou::KuaishouResolver::new(ResolveOptions::default()).unwrap();
        let err = resolver
            .resolve("https://evil.example/not-kuaishou")
            .await
            .unwrap_err();
        assert_eq!(err.info.code, "input.invalid_host");
    }
}
