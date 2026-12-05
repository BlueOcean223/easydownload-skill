use std::{
    collections::BTreeMap, io::Read, path::Path, process::Command, sync::Arc, time::Duration,
};

use axum::{Router, body::Body, extract::Path as AxumPath, http::Response, routing::get};
use easydl::{
    domain::{
        ArchiveEntry, DownloadEvent, DownloadPlan, DownloadSource, DownloadTask, OutputSpec,
        PlanSource, SCHEMA_VERSION,
    },
    downloader::{CollisionPolicy, ExecuteOptions, execute_plan},
};
use serde_json::Value;
use tempfile::tempdir;
use time::OffsetDateTime;
use tokio::{net::TcpListener, task::JoinHandle};
use zip::ZipArchive;

#[tokio::test]
async fn deduplicates_archive_and_directory_files_by_sha256() {
    let server = ImageServer::start().await;
    let output = tempdir().unwrap();

    // Archive task with 3 entries where #1 and #2 have identical bytes.
    let archive_plan = DownloadPlan {
        schema_version: SCHEMA_VERSION,
        created_at: OffsetDateTime::now_utc(),
        expires_at: None,
        source: PlanSource {
            platform: "douyin".to_owned(),
            media_id: "7706837708078108415".to_owned(),
        },
        tasks: vec![DownloadTask::Archive {
            id: "7706837708078108415-comments".to_owned(),
            entries: vec![
                ArchiveEntry {
                    id: "comment-1".to_owned(),
                    path: "01_author.jpg".to_owned(),
                    sources: vec![source(&server.url("/img/dup-a.jpg"))],
                },
                ArchiveEntry {
                    id: "comment-2".to_owned(),
                    path: "02_author.jpg".to_owned(),
                    sources: vec![source(&server.url("/img/dup-b.jpg"))],
                },
                ArchiveEntry {
                    id: "comment-3".to_owned(),
                    path: "03_user.jpg".to_owned(),
                    sources: vec![source(&server.url("/img/unique.jpg"))],
                },
            ],
            output: OutputSpec {
                relative_path: "comments.zip".to_owned(),
            },
        }],
    };

    let summary = execute_plan(
        archive_plan,
        ExecuteOptions {
            output_root: output.path().to_path_buf(),
            collision: CollisionPolicy::Skip,
            timeout: Duration::from_secs(10),
            item_concurrency: 2,
            dedupe: true,
            ..ExecuteOptions::default()
        },
        Arc::new(|_: &DownloadEvent| {}),
    )
    .await
    .unwrap();

    assert!(summary.success);
    assert_eq!(summary.artifacts.len(), 1);
    assert_eq!(summary.skipped.len(), 1);
    assert_eq!(summary.skipped[0].reason.code, "download.duplicate_content");

    let file = std::fs::File::open(output.path().join("comments.zip")).unwrap();
    let mut zip = ZipArchive::new(file).unwrap();
    assert_eq!(zip.len(), 2);
    let mut names = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        names.push((entry.name().to_owned(), data));
    }
    assert_eq!(names[0].0, "01_author.jpg");
    assert_eq!(names[0].1, b"SAME-WALLPAPER-BYTES");
    assert_eq!(names[1].0, "03_user.jpg");
    assert_eq!(names[1].1, b"UNIQUE-IMAGE-BYTES");

    // Directory mode (multiple File tasks) with item_concurrency = 1 for deterministic ordering.
    let dir_out = tempdir().unwrap();
    let dir_plan = DownloadPlan {
        schema_version: SCHEMA_VERSION,
        created_at: OffsetDateTime::now_utc(),
        expires_at: None,
        source: PlanSource {
            platform: "douyin".to_owned(),
            media_id: "7706837708078108415".to_owned(),
        },
        tasks: vec![
            DownloadTask::File {
                id: "c1".to_owned(),
                sources: vec![source(&server.url("/img/dup-a.jpg"))],
                output: OutputSpec {
                    relative_path: "dir/01.jpg".to_owned(),
                },
            },
            DownloadTask::File {
                id: "c2".to_owned(),
                sources: vec![source(&server.url("/img/dup-b.jpg"))],
                output: OutputSpec {
                    relative_path: "dir/02.jpg".to_owned(),
                },
            },
            DownloadTask::File {
                id: "c3".to_owned(),
                sources: vec![source(&server.url("/img/unique.jpg"))],
                output: OutputSpec {
                    relative_path: "dir/03.jpg".to_owned(),
                },
            },
        ],
    };

    let dir_summary = execute_plan(
        dir_plan,
        ExecuteOptions {
            output_root: dir_out.path().to_path_buf(),
            collision: CollisionPolicy::Skip,
            timeout: Duration::from_secs(10),
            item_concurrency: 1,
            dedupe: true,
            ..ExecuteOptions::default()
        },
        Arc::new(|_: &DownloadEvent| {}),
    )
    .await
    .unwrap();

    assert!(dir_summary.success);
    assert_eq!(dir_summary.artifacts.len(), 2);
    assert_eq!(dir_summary.skipped.len(), 1);
    assert_eq!(
        dir_summary.skipped[0].reason.code,
        "download.duplicate_content"
    );
    assert!(dir_out.path().join("dir/01.jpg").exists());
    assert!(!dir_out.path().join("dir/02.jpg").exists());
    assert!(dir_out.path().join("dir/03.jpg").exists());
}

#[test]
fn short_circuits_douyin_cli_and_comment_flags_while_upstream_is_removed() {
    // 抖音官方 douyin-open-cli（v1.0.12）暂时移除了 comment / video get / user profile 等命令，
    // 验证 CLI 已不再对外暴露相关命令与参数。
    let root_help = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(root_help.status.success());
    let root_text = String::from_utf8(root_help.stdout).unwrap();
    assert!(!root_text.contains("--douyin-cli"));

    for subcmd in ["inspect", "plan", "download"] {
        let help = Command::new(env!("CARGO_BIN_EXE_easydl"))
            .args([subcmd, "--help"])
            .output()
            .unwrap();
        assert!(help.status.success());
        let text = String::from_utf8(help.stdout).unwrap();
        for hidden_flag in [
            "--comments",
            "--comment-mode",
            "--author-only",
            "--max-comment-pages",
            "--max-reply-threads",
            "--douyin-cli",
            "--no-dedupe",
        ] {
            assert!(
                !text.contains(hidden_flag),
                "{subcmd} --help should not expose {hidden_flag}"
            );
        }
    }

    let exec_help = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .args(["execute", "--help"])
        .output()
        .unwrap();
    assert!(exec_help.status.success());
    let exec_text = String::from_utf8(exec_help.stdout).unwrap();
    assert!(!exec_text.contains("--douyin-auth"));
    assert!(!exec_text.contains("--douyin-cli"));
    assert!(!exec_text.contains("douyin-cli"));

    for rejected_args in [
        vec!["inspect", "7706837708078108415", "--comments", "--json"],
        vec!["plan", "7706837708078108415", "--comments"],
        vec!["download", "7706837708078108415", "--comments", "--json"],
        vec!["execute", "--douyin-auth", "status", "--json"],
        vec![
            "--douyin-cli",
            "/tmp/douyin-open-cli",
            "inspect",
            "7706837708078108415",
        ],
        vec![
            "execute",
            "--config",
            "set",
            "--config-key",
            "douyin-cli",
            "--config-value",
            "/tmp/douyin-open-cli",
            "--json",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_easydl"))
            .args(&rejected_args)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "expected CLI to reject short-circuited args: {rejected_args:?}"
        );
    }
}

#[test]
#[ignore = "抖音官方 douyin-open-cli（v1.0.12）暂时移除了评论与用户资料等命令，CLI 入口已临时短路，有待观察"]
fn rejects_comments_on_non_douyin_input_and_invalid_douyin_auth_args() {
    let non_douyin = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .args(["inspect", "BV1xx411c7mD", "--comments", "--json"])
        .output()
        .unwrap();
    assert!(!non_douyin.status.success());
    let error: Value = serde_json::from_slice(&non_douyin.stderr).unwrap();
    assert_eq!(error["error"]["code"], "platform.unsupported");

    let bad_auth = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .args([
            "execute",
            "--douyin-auth",
            "status",
            "--output-dir",
            "ignored",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!bad_auth.status.success());
    let error: Value = serde_json::from_slice(&bad_auth.stderr).unwrap();
    assert_eq!(error["error"]["code"], "cli.invalid_arguments");

    let missing_cli = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .args([
            "--douyin-cli",
            "/nonexistent/douyin-open-cli-missing",
            "execute",
            "--douyin-auth",
            "status",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!missing_cli.status.success());
    let error: Value = serde_json::from_slice(&missing_cli.stderr).unwrap();
    assert_eq!(error["error"]["code"], "douyin_cli.not_found");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "抖音官方 douyin-open-cli（v1.0.12）暂时移除了评论与用户资料等命令，CLI 入口已临时短路，有待观察"]
async fn inspects_plans_and_downloads_douyin_comment_images_with_replies_and_dedupe() {
    let server = ImageServer::start().await;
    let temp = tempdir().unwrap();
    let config_dir = temp.path().join("cfg");
    let fake_cli = temp.path().join("fake-douyin-open-cli.sh");
    write_fake_douyin_cli(&fake_cli, &server.base, true).await;

    // 1. Inspect with --comments --json
    let inspect_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args([
            "--douyin-cli",
            fake_cli.to_str().unwrap(),
            "inspect",
            "7706837708078108415",
            "--comments",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        inspect_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let inspect_text = String::from_utf8(inspect_out.stdout).unwrap();
    assert!(
        !inspect_text.contains(&server.base),
        "inspect output must not leak CDN URLs"
    );
    assert!(
        !inspect_text.contains("sticker"),
        "stickers must be ignored"
    );
    let inspect: Value = serde_json::from_str(&inspect_text).unwrap();
    assert_eq!(inspect["platform"], "douyin");
    assert_eq!(inspect["media"]["kind"], "album");
    assert_eq!(inspect["media"]["title"], "谁与我生死与共");
    assert_eq!(inspect["requirements"]["login"], false);
    let images = inspect["choices"]["images"].as_array().unwrap();
    // 2 author reply images (different URIs, identical bytes) + 1 top user image = 3
    assert_eq!(images.len(), 3);
    assert_eq!(images[0]["isAuthor"], true);
    assert_eq!(images[0]["isReply"], true);
    assert_eq!(images[0]["diggCount"], 10);
    assert_eq!(images[2]["isAuthor"], false);
    assert_eq!(images[2]["isReply"], false);

    // 2. Inspect with --author-only
    let author_only = tokio::process::Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args([
            "--douyin-cli",
            fake_cli.to_str().unwrap(),
            "inspect",
            "7706837708078108415",
            "--comments",
            "--author-only",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(author_only.status.success());
    let author_inspect: Value = serde_json::from_slice(&author_only.stdout).unwrap();
    assert_eq!(
        author_inspect["choices"]["images"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 3. Download default ZIP with default SHA-256 deduplication
    let out_zip_dir = temp.path().join("out-zip");
    let download_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args([
            "--douyin-cli",
            fake_cli.to_str().unwrap(),
            "download",
            "7706837708078108415",
            "--comments",
            "--output-dir",
            out_zip_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        download_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&download_out.stderr)
    );
    let summary: Value = serde_json::from_slice(&download_out.stdout).unwrap();
    assert_eq!(summary["success"], true);
    assert_eq!(summary["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(summary["skipped"].as_array().unwrap().len(), 1);
    assert_eq!(
        summary["skipped"][0]["reason"]["code"],
        "download.duplicate_content"
    );

    let zip_path = summary["artifacts"][0]["path"].as_str().unwrap();
    let mut zip = ZipArchive::new(std::fs::File::open(zip_path).unwrap()).unwrap();
    assert_eq!(zip.len(), 2, "duplicate author upload must be deduped");
    let mut names = Vec::new();
    for i in 0..zip.len() {
        names.push(zip.by_index(i).unwrap().name().to_owned());
    }
    assert!(names[0].contains("_author_2160x2880_"));
    assert!(names[1].contains("_user_1206x2622_"));

    // 4. Download directory mode with --no-dedupe keeps all 3 files
    let out_nodup_dir = temp.path().join("out-nodup");
    let nodup_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args([
            "--douyin-cli",
            fake_cli.to_str().unwrap(),
            "download",
            "7706837708078108415",
            "--comments",
            "--album-output",
            "directory",
            "--no-dedupe",
            "--output-dir",
            out_nodup_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(nodup_out.status.success());
    let nodup_summary: Value = serde_json::from_slice(&nodup_out.stdout).unwrap();
    assert_eq!(nodup_summary["artifacts"].as_array().unwrap().len(), 3);
    assert_eq!(nodup_summary["skipped"].as_array().unwrap().len(), 0);
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "抖音官方 douyin-open-cli（v1.0.12）暂时移除了评论与用户资料等命令，CLI 入口已临时短路，有待观察"]
async fn reports_login_required_on_inspect_and_fails_on_plan() {
    let temp = tempdir().unwrap();
    let config_dir = temp.path().join("cfg");
    let fake_cli = temp.path().join("fake-douyin-open-cli-unauth.sh");
    write_fake_douyin_cli(&fake_cli, "http://127.0.0.1:1", false).await;

    let inspect_out = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args([
            "--douyin-cli",
            fake_cli.to_str().unwrap(),
            "inspect",
            "7706837708078108415",
            "--comments",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(inspect_out.status.success());
    let inspect: Value = serde_json::from_slice(&inspect_out.stdout).unwrap();
    assert_eq!(inspect["requirements"]["login"], true);
    assert!(inspect["choices"]["images"].as_array().unwrap().is_empty());

    let plan_out = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args([
            "--douyin-cli",
            fake_cli.to_str().unwrap(),
            "plan",
            "7706837708078108415",
            "--comments",
        ])
        .output()
        .unwrap();
    assert!(!plan_out.status.success());
    let error: Value = serde_json::from_slice(&plan_out.stderr).unwrap();
    assert_eq!(error["error"]["code"], "auth.required");
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "抖音官方 douyin-open-cli（v1.0.12）暂时移除了评论与用户资料等命令，CLI 入口已临时短路，有待观察"]
async fn exposes_douyin_auth_create_poll_status_logout_and_config_key() {
    let temp = tempdir().unwrap();
    let config_dir = temp.path().join("cfg");
    let fake_cli = temp.path().join("fake-douyin-auth.sh");
    write_fake_douyin_cli(&fake_cli, "http://127.0.0.1:1", true).await;

    // Save douyin-cli via runtime config
    let set_cfg = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args([
            "execute",
            "--config",
            "set",
            "--config-key",
            "douyin-cli",
            "--config-value",
            fake_cli.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(set_cfg.status.success());
    let cfg: Value = serde_json::from_slice(&set_cfg.stdout).unwrap();
    assert_eq!(cfg["douyinCli"], fake_cli.to_str().unwrap());

    // Now invoke --douyin-auth without passing --douyin-cli; it must load from config.json.
    let create = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args(["execute", "--douyin-auth", "create", "--json"])
        .output()
        .unwrap();
    assert!(create.status.success());
    let create_json: Value = serde_json::from_slice(&create.stdout).unwrap();
    assert_eq!(create_json["status"], "pending");
    assert_eq!(create_json["qrPath"], "/tmp/fake-douyin-qr.png");

    let poll = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args(["execute", "--douyin-auth", "poll", "--json"])
        .output()
        .unwrap();
    assert!(poll.status.success());
    let poll_json: Value = serde_json::from_slice(&poll.stdout).unwrap();
    assert_eq!(poll_json["loggedIn"], true);

    let status = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args(["execute", "--douyin-auth", "status", "--json"])
        .output()
        .unwrap();
    assert!(status.status.success());
    let status_json: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status_json["commentsReady"], true);

    let logout = Command::new(env!("CARGO_BIN_EXE_easydl"))
        .env("EASYDL_CONFIG_DIR", &config_dir)
        .args(["execute", "--douyin-auth", "logout", "--json"])
        .output()
        .unwrap();
    assert!(logout.status.success());
    let logout_json: Value = serde_json::from_slice(&logout.stdout).unwrap();
    assert_eq!(logout_json["cleared"], true);
}

fn source(url: &str) -> DownloadSource {
    DownloadSource {
        url: url.to_owned(),
        headers: BTreeMap::new(),
        auth_ref: None,
    }
}

struct ImageServer {
    base: String,
    handle: JoinHandle<()>,
}

impl ImageServer {
    async fn start() -> Self {
        let app = Router::new().route("/img/{name}", get(serve_image));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base: format!("http://{addr}"),
            handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }
}

impl Drop for ImageServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn serve_image(AxumPath(name): AxumPath<String>) -> Response<Body> {
    let bytes: &'static [u8] = match name.as_str() {
        "dup-a.jpg" | "dup-b.jpg" | "dup-a.image" => b"SAME-WALLPAPER-BYTES",
        "unique.jpg" => b"UNIQUE-IMAGE-BYTES",
        _ => b"OTHER-BYTES",
    };
    Response::builder()
        .status(200)
        .header("Content-Type", "image/jpeg")
        .header("Content-Length", bytes.len().to_string())
        .body(Body::from(bytes))
        .unwrap()
}

#[cfg(unix)]
async fn write_fake_douyin_cli(path: &Path, image_base: &str, logged_in: bool) {
    use std::os::unix::fs::PermissionsExt;

    let status_json = if logged_in {
        r#"{"ok":true,"data":{"credential_status":"valid","expires_at":"2026-12-05T00:00:00+08:00","logged_in":true,"missing_scopes":[],"open_id":"open_self"}}"#
    } else {
        r#"{"ok":true,"data":{"credential_status":"credentials_missing","logged_in":false,"missing_scopes":["user.video.list.info"]}}"#
    };

    let script = format!(
        r#"#!/bin/sh
cmd="$1 $2"
case "$cmd" in
  "auth status")
    printf '%s\n' '{status_json}'
    ;;
  "auth login")
    if [ "$3" = "--begin" ]; then
      printf 'QR image: /tmp/fake-douyin-qr.png\n'
      printf '█████\n'
      printf 'Open the QR image above to scan.\n'
      printf '%s\n' '{{"ok":true,"data":{{"status":"pending","qr_image_path":"/tmp/fake-douyin-qr.png","verification_url":"https://api.amemv.com/scan","expires_at":"2026-12-04T16:30:00+08:00","retry_after_seconds":1}}}}'
    else
      printf '%s\n' '{{"ok":true,"data":{{"status":"success","logged_in":true,"expires_at":"2026-12-05T00:00:00+08:00"}}}}'
    fi
    ;;
  "auth logout")
    printf '%s\n' '{{"ok":true,"data":{{"logged_in":false}}}}'
    ;;
  "video get")
    printf '%s\n' '{{"ok":true,"data":{{"data":{{"VideoInfo":{{"7706837708078108415":{{"ItemInfo":{{"BaseInfo":{{"Id":7706837708078108415,"OpenUserId":"author_uid_1","Desc":"谁与我生死与共"}},"StatisticsInfo":{{"CommentCountI64":4}}}}}}}}}}}}}}'
    ;;
  "comment list")
    printf '%s\n' '{{"ok":true,"data":{{"http_responses":[{{"body":{{"err_no":0,"data":{{"total":4,"cursor":50,"has_more":0,"comments":[{{"cid":"100","text":"求壁纸","digg_count":30,"user":{{"nickname":"粉丝1","open_uid":"fan_1"}},"sticker":{{"animate_url":{{"url_list":["{image_base}/img/sticker.webp"]}}}}}},{{"cid":"200","text":"求原图","digg_count":20,"user":{{"nickname":"粉丝2","open_uid":"fan_2"}}}},{{"cid":"300","text":"第一","digg_count":1,"user":{{"nickname":"路人","open_uid":"fan_3"}},"image_list":[{{"origin_url":{{"width":1206,"height":2622,"uri":"tos-cn/user-unique","url_list":["{image_base}/img/unique.jpg?x-expires=1893456000"]}},"download_url":{{"url_list":["{image_base}/img/watermark.jpg?sc=watermark"]}}}}]}}]}}}}}}]}}}}'
    ;;
  "comment reply-list")
    cid=""
    prev=""
    for arg in "$@"; do
      if [ "$prev" = "--comment-id" ]; then
        cid="$arg"
      fi
      prev="$arg"
    done
    if [ "$cid" = "100" ]; then
      printf '%s\n' '{{"ok":true,"data":{{"http_responses":[{{"body":{{"err_no":0,"data":{{"total":1,"cursor":50,"has_more":0,"comments":[{{"cid":"101","text":"","digg_count":10,"user":{{"nickname":"妹妹.","open_uid":"author_uid_1"}},"image_list":[{{"origin_url":{{"width":2160,"height":2880,"uri":"tos-cn/author-a","url_list":["{image_base}/img/dup-a.image?x-expires=1893456000","{image_base}/img/dup-a.jpg?x-expires=1893456000"]}}}}]}}]}}}}}}]}}}}'
    elif [ "$cid" = "200" ]; then
      printf '%s\n' '{{"ok":true,"data":{{"http_responses":[{{"body":{{"err_no":0,"data":{{"total":1,"cursor":50,"has_more":0,"comments":[{{"cid":"201","text":"","digg_count":5,"user":{{"nickname":"妹妹.","open_uid":"author_uid_1"}},"image_list":[{{"origin_url":{{"width":2160,"height":2880,"uri":"tos-cn/author-b","url_list":["{image_base}/img/dup-b.jpg?x-expires=1893456000"]}}}}]}}]}}}}}}]}}}}'
    else
      printf '%s\n' '{{"ok":true,"data":{{"http_responses":[{{"body":{{"err_no":0,"data":{{"total":0,"cursor":50,"has_more":0,"comments":[]}}}}}}]}}}}'
    fi
    ;;
  *)
    printf '%s\n' '{{"ok":false,"error":{{"code":"UNKNOWN","message":"unknown command"}}}}'
    exit 1
    ;;
esac
"#
    );
    tokio::fs::write(path, script).await.unwrap();
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .await
        .unwrap();
}
