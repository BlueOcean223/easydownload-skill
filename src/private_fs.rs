use std::{
    collections::hash_map::RandomState,
    future::Future,
    hash::BuildHasher,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::errors::{AppError, Result};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static PROCESS_CONFIG_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
const MAX_TEMP_ATTEMPTS: usize = 16;

pub(crate) async fn create_private_dir(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(AppError::new(
            "config.invalid",
            "private directory path must not be empty",
            false,
        ));
    }
    #[cfg(unix)]
    {
        let target = path.to_path_buf();
        tokio::task::spawn_blocking(move || create_private_dir_unix(&target))
            .await
            .map_err(|error| {
                AppError::new(
                    "filesystem.task_failed",
                    format!("private directory creation task failed: {error}"),
                    true,
                )
            })??;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = tokio::fs::symlink_metadata(path).await
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return Err(AppError::new(
                "filesystem.unsafe_path",
                "private directory path must be a regular directory",
                false,
            )
            .with_context("path", path.to_string_lossy().to_string()));
        }
        tokio::fs::create_dir_all(path)
            .await
            .map_err(|error| AppError::filesystem("create private directory", path, &error))?;
        Ok(())
    }
}

#[cfg(unix)]
fn create_private_dir_unix(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(AppError::new(
                "filesystem.unsafe_path",
                "private directory path must be a regular directory, not a symlink",
                false,
            )
            .with_context("path", path.to_string_lossy().to_string()));
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| AppError::filesystem("secure private directory", path, &error))?;
        return Ok(());
    }

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| AppError::filesystem("create private directory", parent, &error))?;
    }

    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(path)
                .map_err(|err| AppError::filesystem("inspect private directory", path, &err))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(AppError::new(
                    "filesystem.unsafe_path",
                    "private directory path must be a regular directory, not a symlink",
                    false,
                )
                .with_context("path", path.to_string_lossy().to_string()));
            }
        }
        Err(error) => {
            return Err(AppError::filesystem(
                "create private directory",
                path,
                &error,
            ));
        }
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| AppError::filesystem("secure private directory", path, &error))?;
    Ok(())
}

pub(crate) async fn with_config_lock<T, F, Fut>(config_dir: &Path, operation: F) -> Result<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    create_private_dir(config_dir).await?;
    let _in_process_guard = PROCESS_CONFIG_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let lock_path = config_dir.join(".easydl.lock");
    let _os_lock_file = tokio::task::spawn_blocking(move || -> Result<std::fs::File> {
        if let Ok(meta) = std::fs::symlink_metadata(&lock_path)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(AppError::new(
                "filesystem.unsafe_path",
                "lock file must be a regular file",
                false,
            )
            .with_context("path", lock_path.to_string_lossy().to_string()));
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&lock_path)
            .map_err(|error| AppError::filesystem("open config lock", &lock_path, &error))?;
        file.lock()
            .map_err(|error| AppError::filesystem("lock config directory", &lock_path, &error))?;
        Ok(file)
    })
    .await
    .map_err(|error| {
        AppError::new(
            "filesystem.task_failed",
            format!("config lock task failed: {error}"),
            true,
        )
    })??;

    operation().await
}

pub(crate) async fn read_private_file_to_string(
    path: &Path,
    max_bytes: usize,
    action: &str,
) -> Result<Option<String>> {
    let meta = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(AppError::filesystem(action, path, &error)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(AppError::new(
            "filesystem.unsafe_path",
            format!("{action} refused: target must be a regular file, not a symlink"),
            false,
        )
        .with_context("path", path.to_string_lossy().to_string()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(AppError::new(
            "filesystem.file_too_large",
            format!("{action} refused: file exceeds size limit"),
            false,
        )
        .with_context("maximum", max_bytes)
        .with_context("path", path.to_string_lossy().to_string()));
    }
    read_bounded_regular_file(path, max_bytes, action)
        .await
        .map(Some)
}

pub(crate) async fn read_bounded_text_file(
    path: &Path,
    max_bytes: usize,
    action: &str,
) -> Result<String> {
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|error| AppError::filesystem(action, path, &error))?;
    if !meta.is_file() {
        return Err(AppError::new(
            "filesystem.unsafe_path",
            format!("{action} refused: target must be a regular file"),
            false,
        )
        .with_context("path", path.to_string_lossy().to_string()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(AppError::new(
            "filesystem.file_too_large",
            format!("{action} refused: file exceeds size limit"),
            false,
        )
        .with_context("maximum", max_bytes)
        .with_context("path", path.to_string_lossy().to_string()));
    }
    read_bounded_regular_file(path, max_bytes, action).await
}

async fn read_bounded_regular_file(path: &Path, max_bytes: usize, action: &str) -> Result<String> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| AppError::filesystem(action, path, &error))?;
    let meta = file
        .metadata()
        .await
        .map_err(|error| AppError::filesystem(action, path, &error))?;
    if !meta.is_file() {
        return Err(AppError::new(
            "filesystem.unsafe_path",
            format!("{action} refused: target must be a regular file"),
            false,
        )
        .with_context("path", path.to_string_lossy().to_string()));
    }
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| AppError::filesystem(action, path, &error))?;
    if bytes.len() > max_bytes {
        return Err(AppError::new(
            "filesystem.file_too_large",
            format!("{action} refused: file exceeds size limit"),
            false,
        )
        .with_context("maximum", max_bytes)
        .with_context("path", path.to_string_lossy().to_string()));
    }
    String::from_utf8(bytes).map_err(|error| {
        AppError::new(
            "filesystem.invalid_utf8",
            format!("failed to {action}: file is not valid UTF-8 ({error})"),
            false,
        )
        .with_context("path", path.to_string_lossy().to_string())
    })
}

pub(crate) async fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    create_private_dir(parent).await?;

    let (mut file, temporary) = create_unique_temp_file(path).await?;
    let commit_result = async {
        set_private_file_permissions_fd(&file, &temporary).await?;
        file.write_all(bytes)
            .await
            .map_err(|error| AppError::filesystem("write private file", &temporary, &error))?;
        file.flush()
            .await
            .map_err(|error| AppError::filesystem("flush private file", &temporary, &error))?;
        file.sync_all()
            .await
            .map_err(|error| AppError::filesystem("sync private file", &temporary, &error))?;
        drop(file);
        atomic_replace(&temporary, path).await
    }
    .await;
    if commit_result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
        return commit_result;
    }
    // File is already atomically published; directory sync errors on FUSE/overlay
    // mounts are best-effort and must not turn a committed write into a failure.
    let _ = sync_parent_directory(parent).await;
    Ok(())
}

async fn create_unique_temp_file(path: &Path) -> Result<(tokio::fs::File, PathBuf)> {
    let mut last_error = None;
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let temporary = temporary_path(path);
        let mut options = tokio::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&temporary).await {
            Ok(file) => return Ok((file, temporary)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                last_error = Some((temporary, error));
                continue;
            }
            Err(error) => {
                return Err(AppError::filesystem(
                    "create temporary private file",
                    &temporary,
                    &error,
                ));
            }
        }
    }
    let (temporary, error) = last_error.unwrap_or_else(|| {
        (
            temporary_path(path),
            std::io::Error::new(ErrorKind::AlreadyExists, "temporary file collision"),
        )
    });
    Err(AppError::filesystem(
        "create temporary private file",
        &temporary,
        &error,
    ))
}

fn temporary_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy())
        .unwrap_or_else(|| "private".into());
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let random = RandomState::new().hash_one((std::process::id(), sequence));
    path.with_file_name(format!(
        ".{name}.{}.{sequence}.{random:016x}.tmp",
        std::process::id()
    ))
}

#[cfg(unix)]
pub(crate) async fn atomic_replace(from: &Path, to: &Path) -> Result<()> {
    tokio::fs::rename(from, to)
        .await
        .map_err(|error| AppError::filesystem("commit file", to, &error))
}

#[cfg(windows)]
pub(crate) async fn atomic_replace(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let from = from
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let to_path = to.to_path_buf();
    let to = to
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        let result = unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            Err(AppError::filesystem(
                "commit file",
                &to_path,
                &std::io::Error::last_os_error(),
            ))
        } else {
            Ok(())
        }
    })
    .await
    .map_err(|error| {
        AppError::new(
            "filesystem.task_failed",
            format!("file commit task failed: {error}"),
            true,
        )
    })?
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn atomic_replace(from: &Path, to: &Path) -> Result<()> {
    tokio::fs::rename(from, to)
        .await
        .map_err(|error| AppError::filesystem("commit file", to, &error))
}

#[cfg(unix)]
async fn sync_parent_directory(path: &Path) -> Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        std::fs::File::open(&path)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| AppError::filesystem("sync private directory", &path, &error))
    })
    .await
    .map_err(|error| {
        AppError::new(
            "filesystem.task_failed",
            format!("private directory sync task failed: {error}"),
            true,
        )
    })?
}

#[cfg(not(unix))]
async fn sync_parent_directory(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
async fn set_private_file_permissions_fd(file: &tokio::fs::File, path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .await
        .map_err(|error| AppError::filesystem("secure private file", path, &error))
}

#[cfg(not(unix))]
async fn set_private_file_permissions_fd(_file: &tokio::fs::File, _path: &Path) -> Result<()> {
    Ok(())
}
