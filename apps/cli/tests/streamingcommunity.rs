use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use ruscello_engine::Url;
use ruscello_testkit::{Reply, StatusCode, TestServer, header};
use tokio::{process::Command, time::timeout};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn html_attr(json: &serde_json::Value) -> String {
    let mut escaped = String::new();
    for ch in json.to_string().chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn query_map(query: &str) -> std::collections::BTreeMap<String, String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

#[tokio::test]
async fn cli_reroutes_streamingcommunity_watch_page_to_media_pipeline() -> TestResult {
    let server = TestServer::start().await?;
    let temp = tempfile::tempdir()?;
    let out_dir = temp.path().join("out");
    fs::create_dir_all(&out_dir)?;

    let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
    let origin = Url::parse(&probe)?.origin().ascii_serialization();

    let _segment_zero = server.route("/sc-cli/0.ts", |_| {
        Reply::bytes("video/mp2t", b"CLI-SEG0-".to_vec())
    });
    let _segment_one = server.route("/sc-cli/1.ts", |_| {
        Reply::bytes("video/mp2t", b"CLI-SEG1".to_vec())
    });
    let _media_playlist = server.route("/sc-cli/720.m3u8", |_| {
        let playlist = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXTINF:4.0,
/sc-cli/0.ts
#EXTINF:4.0,
/sc-cli/1.ts
#EXT-X-ENDLIST
";
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            playlist.as_bytes().to_vec(),
        )
    });

    let master_query: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let master_referer: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let _master = {
        let seen_query = Arc::clone(&master_query);
        let seen_referer = Arc::clone(&master_referer);
        server.route("/playlist/cli-sc", move |request| {
            *locked(&seen_query) = Some(request.uri.query().unwrap_or_default().to_owned());
            *locked(&seen_referer) = request
                .headers
                .get(header::REFERER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let master = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720
/sc-cli/720.m3u8
";
            Reply::bytes("application/vnd.apple.mpegurl", master.as_bytes().to_vec())
        })
    };

    let _embed = server.route("/embed/cli-sc", |request| {
        if request.headers.contains_key(header::REFERER) {
            Reply::html(
                "<html><body><script>\n\
                 window.masterPlaylist = { params: { 'token': 'cli-tok', 'expires': '1900000000', 'asn': '' }, url: '/playlist/cli-sc' };\n\
                 </script></body></html>",
            )
        } else {
            Reply::status(StatusCode::FORBIDDEN)
        }
    });
    let _iframe = server.route("/it/iframe/cli-sc", |_| {
        Reply::html("<html><body><iframe src=\"/embed/cli-sc\"></iframe></body></html>")
    });
    let payload = serde_json::json!({
        "props": {
            "embedUrl": "/it/iframe/cli-sc",
            "scws_url": origin,
            "title": { "name": "CLI Movie" },
        },
    });
    let escaped = html_attr(&payload);
    let watch = server.route("/it/watch/555", move |_| {
        Reply::html(format!(
            "<html><body><div id=\"app\" data-page=\"{escaped}\"></div></body></html>"
        ))
    });

    let output = timeout(
        Duration::from_secs(20),
        Command::new(env!("CARGO_BIN_EXE_ruscello-cli"))
            .args(["--language", "en", "get", &watch, "--quiet", "-o"])
            .arg(&out_dir)
            .env("RUSCELLO_LOG_DIR", temp.path().join("logs"))
            .env("RUSCELLO_DATA_DIR", temp.path().join("data"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await??;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let written_path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    assert_eq!(
        written_path.file_name().and_then(|name| name.to_str()),
        Some("CLI Movie.ts")
    );
    assert_eq!(fs::read(&written_path)?, b"CLI-SEG0-CLI-SEG1");

    // The media pipeline fetched the extension-less master with the token
    // parameters and the embed page as Referer.
    let query = query_map(
        locked(&master_query)
            .as_deref()
            .ok_or("master playlist was never fetched")?,
    );
    assert_eq!(query.get("token").map(String::as_str), Some("cli-tok"));
    assert_eq!(query.get("expires").map(String::as_str), Some("1900000000"));
    assert!(!query.contains_key("asn"), "{query:?}");
    assert_eq!(
        locked(&master_referer).as_deref(),
        Some(format!("{origin}/embed/cli-sc").as_str())
    );
    Ok(())
}
