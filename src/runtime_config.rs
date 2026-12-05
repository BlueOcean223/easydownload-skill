use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    credentials::missing_config_dir_error,
    errors::{AppError, Result},
    private_fs,
};

const MAX_CONFIG_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_CONCURRENCY: usize = 64;
pub(crate) const MAX_CHUNK_CONCURRENCY: usize = 32;

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffmpeg: Option<PathBuf>,
    // 临时短路说明（有待观察）：抖音官方 douyin-open-cli（v1.0.12）暂时移除了评论与用户资料等命令，
    // CLI 不再暴露 douyin-cli 配置键；字段暂予保留以兼容既有 config.json 并便于后续恢复。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub douyin_cli: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_concurrency: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeConfigKey {
    OutputDir,
    Ffmpeg,
    // 临时短路说明（有待观察）：抖音官方 douyin-open-cli 暂时移除了核心业务命令，CLI 入口已隐藏该配置键。
    #[allow(dead_code)]
    DouyinCli,
    Concurrency,
    ChunkConcurrency,
}

impl RuntimeConfig {
    pub(crate) async fn load(config_dir: &Path) -> Result<Self> {
        if config_dir.as_os_str().is_empty() {
            return Err(missing_config_dir_error());
        }
        let path = config_dir.join("config.json");
        let Some(text) =
            private_fs::read_private_file_to_string(&path, MAX_CONFIG_BYTES, "read runtime config")
                .await?
        else {
            return Ok(Self::default());
        };
        let config: Self = serde_json::from_str(&text).map_err(|error| {
            AppError::new(
                "config.invalid",
                format!("invalid runtime config: {error}"),
                false,
            )
            .with_context("path", path.to_string_lossy().to_string())
        })?;
        config.validate()?;
        Ok(config)
    }

    pub(crate) async fn set(config_dir: &Path, key: RuntimeConfigKey, value: &str) -> Result<Self> {
        if config_dir.as_os_str().is_empty() {
            return Err(missing_config_dir_error());
        }
        private_fs::with_config_lock(config_dir, || async {
            let mut config = Self::load(config_dir).await?;
            match key {
                RuntimeConfigKey::OutputDir => {
                    config.output_dir = Some(parse_path(value, "outputDir")?);
                }
                RuntimeConfigKey::Ffmpeg => {
                    config.ffmpeg = Some(parse_path(value, "ffmpeg")?);
                }
                RuntimeConfigKey::DouyinCli => {
                    config.douyin_cli = Some(parse_path(value, "douyinCli")?);
                }
                RuntimeConfigKey::Concurrency => {
                    config.concurrency =
                        Some(parse_bounded_usize(value, "concurrency", MAX_CONCURRENCY)?);
                }
                RuntimeConfigKey::ChunkConcurrency => {
                    config.chunk_concurrency = Some(parse_bounded_usize(
                        value,
                        "chunkConcurrency",
                        MAX_CHUNK_CONCURRENCY,
                    )?);
                }
            }
            config.write(config_dir).await?;
            Ok(config)
        })
        .await
    }

    async fn write(&self, config_dir: &Path) -> Result<()> {
        self.validate()?;
        let path = config_dir.join("config.json");
        let mut bytes = serde_json::to_vec_pretty(self).map_err(|error| {
            AppError::new(
                "config.invalid",
                format!("failed to serialize runtime config: {error}"),
                false,
            )
        })?;
        bytes.push(b'\n');
        private_fs::atomic_write_private(&path, &bytes).await
    }

    fn validate(&self) -> Result<()> {
        if self
            .concurrency
            .is_some_and(|value| value == 0 || value > MAX_CONCURRENCY)
            || self
                .chunk_concurrency
                .is_some_and(|value| value == 0 || value > MAX_CHUNK_CONCURRENCY)
        {
            return Err(AppError::new(
                "config.invalid",
                format!(
                    "configured concurrency must be in 1..={MAX_CONCURRENCY} and chunkConcurrency in 1..={MAX_CHUNK_CONCURRENCY}"
                ),
                false,
            ));
        }
        if self
            .output_dir
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
            || self
                .ffmpeg
                .as_ref()
                .is_some_and(|path| path.as_os_str().is_empty())
            || self
                .douyin_cli
                .as_ref()
                .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(AppError::new(
                "config.invalid",
                "configured paths must not be empty",
                false,
            ));
        }
        Ok(())
    }
}

fn parse_path(value: &str, key: &str) -> Result<PathBuf> {
    let value = value.trim();
    if value.is_empty() {
        return Err(AppError::new(
            "config.invalid",
            format!("{key} must not be empty"),
            false,
        ));
    }
    Ok(PathBuf::from(value))
}

fn parse_bounded_usize(value: &str, key: &str, maximum: usize) -> Result<usize> {
    value
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0 && *value <= maximum)
        .ok_or_else(|| {
            AppError::new(
                "config.invalid",
                format!("{key} must be an integer between 1 and {maximum}"),
                false,
            )
        })
}

#[cfg(test)]
mod tests {
    use super::{RuntimeConfig, RuntimeConfigKey};
    use tempfile::tempdir;

    #[tokio::test]
    async fn atomically_updates_legacy_runtime_config_with_private_permissions() {
        let directory = tempdir().unwrap();
        tokio::fs::write(
            directory.path().join("config.json"),
            r#"{"outputDir":"downloads","concurrency":2}"#,
        )
        .await
        .unwrap();
        let config = RuntimeConfig::set(directory.path(), RuntimeConfigKey::ChunkConcurrency, "3")
            .await
            .unwrap();
        assert_eq!(config.output_dir.unwrap().to_string_lossy(), "downloads");
        assert_eq!(config.concurrency, Some(2));
        assert_eq!(config.chunk_concurrency, Some(3));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                tokio::fs::metadata(directory.path().join("config.json"))
                    .await
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(std::fs::read_dir(directory.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }

    #[tokio::test]
    async fn rejects_zero_concurrency_without_replacing_existing_config() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("config.json");
        tokio::fs::write(&path, r#"{"concurrency":2}"#)
            .await
            .unwrap();
        assert_eq!(
            RuntimeConfig::set(directory.path(), RuntimeConfigKey::Concurrency, "0")
                .await
                .unwrap_err()
                .info
                .code,
            "config.invalid"
        );
        assert_eq!(
            RuntimeConfig::load(directory.path())
                .await
                .unwrap()
                .concurrency,
            Some(2)
        );
    }
}
