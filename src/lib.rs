mod auth;

pub mod bilibili_auth;
pub mod cli;
pub(crate) mod credentials;
pub mod domain;
pub mod douyin_cli;
pub mod downloader;
pub mod errors;
pub mod platforms;
pub(crate) mod private_fs;
pub(crate) mod runtime_config;

pub(crate) fn build_proxy(raw: &str) -> errors::Result<reqwest::Proxy> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| errors::AppError::new("proxy.invalid", "invalid proxy URL", false))?;
    if !matches!(
        parsed.scheme(),
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) || !parsed.has_host()
    {
        return Err(errors::AppError::new(
            "proxy.invalid",
            "proxy URL must use an http, https, or socks scheme with a host",
            false,
        ));
    }
    reqwest::Proxy::all(trimmed)
        .map_err(|_| errors::AppError::new("proxy.invalid", "invalid proxy URL", false))
}
