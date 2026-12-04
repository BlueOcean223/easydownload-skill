use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect},
    routing::get,
};
use easydl::{
    domain::{
        DownloadEvent, DownloadPlan, DownloadSource, DownloadTask, OutputSpec, PlanSource,
        SCHEMA_VERSION,
    },
    downloader::{CollisionPolicy, ExecuteOptions, execute_plan},
};
use tempfile::tempdir;
use time::OffsetDateTime;
use tokio::{net::TcpListener, task::JoinHandle};

#[tokio::test]
async fn follows_http_redirects_without_leaking_executor_state() {
    let server = RedirectServer::start().await;
    let output = tempdir().unwrap();
    let summary = execute_plan(
        plan(&server.url("/redirect")),
        options(output.path()),
        Arc::new(|_: &DownloadEvent| {}),
    )
    .await
    .unwrap();
    assert!(summary.success);
    assert_eq!(
        tokio::fs::read(output.path().join("file.bin"))
            .await
            .unwrap(),
        b"redirected"
    );
}

#[tokio::test]
async fn rejects_redirects_to_non_http_schemes() {
    let server = RedirectServer::start().await;
    let output = tempdir().unwrap();
    let summary = execute_plan(
        plan(&server.url("/unsafe")),
        options(output.path()),
        Arc::new(|_: &DownloadEvent| {}),
    )
    .await
    .unwrap();
    assert!(!summary.success);
    assert_eq!(summary.failures[0].error.code, "download.sources_exhausted");
    assert_eq!(
        summary.failures[0].error.context["lastCode"],
        "http.unsafe_redirect"
    );
}

#[tokio::test]
async fn does_not_follow_305_use_proxy_status() {
    let server = RedirectServer::start().await;
    let output = tempdir().unwrap();
    let summary = execute_plan(
        plan(&server.url("/use-proxy")),
        options(output.path()),
        Arc::new(|_: &DownloadEvent| {}),
    )
    .await
    .unwrap();
    assert!(!summary.success);
    assert_eq!(summary.failures[0].error.code, "download.sources_exhausted");
    assert_eq!(summary.failures[0].error.context["lastCode"], "http.status");
    assert!(!output.path().join("file.bin").exists());
}

#[tokio::test]
async fn strips_custom_headers_on_cross_origin_redirect() {
    let target = RedirectServer::start().await;
    let origin = RedirectServer::start_with_cross_origin(&target.url("/file")).await;
    let output = tempdir().unwrap();
    let mut plan = plan(&origin.url("/cross-origin"));
    let DownloadTask::File { sources, .. } = &mut plan.tasks[0] else {
        panic!("expected file task");
    };
    sources[0].headers = BTreeMap::from([
        ("Origin".to_owned(), "https://origin.example".to_owned()),
        ("Referer".to_owned(), "https://origin.example/".to_owned()),
        ("X-Custom-Header".to_owned(), "secret-val".to_owned()),
        ("User-Agent".to_owned(), "easydl-test-agent".to_owned()),
    ]);

    let summary = execute_plan(
        plan,
        options(output.path()),
        Arc::new(|_: &DownloadEvent| {}),
    )
    .await
    .unwrap();
    assert!(summary.success);
    let seen = target.file_headers();
    assert!(!seen.is_empty());
    for headers in seen {
        assert!(!headers.contains_key("x-custom-header"));
        assert!(!headers.contains_key("origin"));
        assert_eq!(
            headers.get("referer").map(String::as_str),
            Some("https://origin.example/")
        );
        assert_eq!(
            headers.get("user-agent").map(String::as_str),
            Some("easydl-test-agent")
        );
    }
}

fn plan(url: &str) -> DownloadPlan {
    DownloadPlan {
        schema_version: SCHEMA_VERSION,
        created_at: OffsetDateTime::now_utc(),
        expires_at: None,
        source: PlanSource {
            platform: "fixture".to_owned(),
            media_id: "redirect".to_owned(),
        },
        tasks: vec![DownloadTask::File {
            id: "redirect".to_owned(),
            sources: vec![DownloadSource {
                url: url.to_owned(),
                headers: Default::default(),
                auth_ref: None,
            }],
            output: OutputSpec {
                relative_path: "file.bin".to_owned(),
            },
        }],
    }
}

fn options(output_root: &std::path::Path) -> ExecuteOptions {
    ExecuteOptions {
        output_root: output_root.to_path_buf(),
        collision: CollisionPolicy::Skip,
        timeout: Duration::from_secs(5),
        ..ExecuteOptions::default()
    }
}

type HeaderLog = Arc<Mutex<Vec<BTreeMap<String, String>>>>;

struct RedirectServer {
    base: String,
    seen_headers: HeaderLog,
    task: JoinHandle<()>,
}

impl RedirectServer {
    async fn start() -> Self {
        Self::start_inner(None).await
    }

    async fn start_with_cross_origin(cross_target: &str) -> Self {
        Self::start_inner(Some(cross_target.to_owned())).await
    }

    async fn start_inner(cross_target: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen_headers: HeaderLog = Arc::new(Mutex::new(Vec::new()));
        let cross_target = Arc::new(cross_target);
        let app = Router::new()
            .route("/redirect", get(|| async { Redirect::temporary("/file") }))
            .route(
                "/file",
                get(
                    |State(headers_log): State<HeaderLog>, headers: HeaderMap| async move {
                        let map = headers
                            .iter()
                            .filter_map(|(k, v)| {
                                v.to_str()
                                    .ok()
                                    .map(|val| (k.as_str().to_ascii_lowercase(), val.to_owned()))
                            })
                            .collect::<BTreeMap<_, _>>();
                        headers_log.lock().unwrap().push(map);
                        "redirected"
                    },
                ),
            )
            .with_state(Arc::clone(&seen_headers))
            .route(
                "/cross-origin",
                get({
                    let cross_target = Arc::clone(&cross_target);
                    move || {
                        let target = cross_target.clone();
                        async move {
                            let location = target.as_deref().unwrap_or("/file");
                            (
                                StatusCode::FOUND,
                                [(header::LOCATION, HeaderValue::from_str(location).unwrap())],
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/use-proxy",
                get(|| async {
                    (
                        StatusCode::USE_PROXY,
                        [(header::LOCATION, HeaderValue::from_static("/file"))],
                    )
                        .into_response()
                }),
            )
            .route(
                "/unsafe",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(
                            header::LOCATION,
                            HeaderValue::from_static("file:///tmp/secret"),
                        )],
                    )
                        .into_response()
                }),
            );
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base,
            seen_headers,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn file_headers(&self) -> Vec<BTreeMap<String, String>> {
        self.seen_headers.lock().unwrap().clone()
    }
}

impl Drop for RedirectServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
