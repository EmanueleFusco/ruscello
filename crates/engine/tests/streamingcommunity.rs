//! End-to-end coverage of the StreamingCommunity reroute (ADR-0016): a watch
//! page resolves through iframe and embed into a tokenised HLS master playlist
//! with no `.m3u8` extension, which the engine must force into the media
//! pipeline and download as a decrypted AES-128 stream. A plain HTTP control
//! download proves the reroute plumbing leaves ordinary transfers alone.

use std::{
    error::Error,
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use aes::cipher::{BlockModeEncrypt as _, KeyIvInit as _, block_padding::Pkcs7};
use ruscello_core::{DownloadId, FileType, Source, Status};
use ruscello_engine::{
    AddDownload, EngineEvent, EngineHandle, EngineOptions, MediaKind, MediaRequest, Url,
};
use ruscello_testkit::{FileSpec, Reply, StatusCode, TestServer, header};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

type TestResult = Result<(), Box<dyn Error>>;

/// Single-variant master playlist served under a tokenised, extension-less URL.
const MASTER_PLAYLIST: &str = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720
/sc/720.m3u8
";

/// Media playlist whose segments are AES-128-CBC encrypted with an explicit IV.
const MEDIA_PLAYLIST: &str = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI=\"/sc/enc.key\",IV=0x000102030405060708090a0b0c0d0e0f
#EXTINF:4.0,
/sc/0.ts
#EXTINF:4.0,
/sc/1.ts
#EXT-X-ENDLIST
";

/// AES-128-CBC/PKCS7 fixture helper mirroring the `ruscello-media` test setup.
fn encrypt_aes128(key: &[u8; 16], iv: &[u8; 16], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let padded_len = ((plaintext.len() / 16) + 1) * 16;
    let mut buf = vec![0_u8; padded_len];
    buf[..plaintext.len()].copy_from_slice(plaintext);
    let cipher = cbc::Encryptor::<aes::Aes128>::new_from_slices(key, iv)
        .map_err(|error| format!("cipher init failed: {error}"))?;
    let encrypted = cipher
        .encrypt_padded::<Pkcs7>(&mut buf, plaintext.len())
        .map_err(|error| format!("encrypt failed: {error}"))?;
    Ok(encrypted.to_vec())
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Escapes a JSON value for a double-quoted HTML attribute, mirroring the
/// watch pages' HTML-escaped `data-page` payload.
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

/// Builds a movie watch page whose escaped `data-page` payload mirrors the
/// StreamingCommunity shape verified on the live site. `origin` is the
/// `scws_url` the plugin must honour instead of hard-coding a domain.
fn watch_page(origin: &str, embed_url: &str, title: &str) -> String {
    let payload = serde_json::json!({
        "props": {
            "embedUrl": embed_url,
            "scws_url": origin,
            "title": { "name": title },
        },
    });
    let escaped = html_attr(&payload);
    format!("<html><body><div id=\"app\" data-page=\"{escaped}\"></div></body></html>")
}

async fn wait_for_status(
    events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
    target_id: DownloadId,
    target_status: Status,
) -> TestResult {
    timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(EngineEvent::StatusChanged { id, status })
                    if id == target_id && status == target_status =>
                {
                    return Ok(());
                }
                Ok(EngineEvent::StatusChanged { id, status })
                    if id == target_id && matches!(status, Status::Failed { .. }) =>
                {
                    return Err(format!("download failed unexpectedly: {status:?}").into());
                }
                Ok(_) => {}
                Err(error) => return Err(Box::new(error) as Box<dyn Error>),
            }
        }
    })
    .await?
}
#[tokio::test]
async fn streaming_community_chain_downloads_decrypted_hls_stream() -> TestResult {
    let server = TestServer::start().await?;
    let temp = tempfile::tempdir()?;
    let dest = temp.path().join("downloads");
    fs::create_dir_all(&dest)?;

    // Derive the server origin for the `scws_url` fixture: the plugin joins the
    // master playlist against the page-provided origin, never a hard-coded one.
    let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
    let origin = Url::parse(&probe)?.origin().ascii_serialization();

    let key: [u8; 16] = *b"ruscello-aes-key";
    let iv: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    let plaintexts: [&[u8]; 2] = [b"SC-E2E-SEGMENT-ZERO|", b"SC-E2E-SEGMENT-ONE"];
    let encrypted: Vec<Vec<u8>> = plaintexts
        .iter()
        .map(|plain| encrypt_aes128(&key, &iv, plain))
        .collect::<Result<_, _>>()
        .map_err(|error| format!("aes setup failed: {error}"))?;

    // The embed page rejects requests without a Referer, mirroring the real
    // site; the plugin must send the iframe URL as the Referer.
    let embed_referer: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let embed = server.route("/embed/xyz", {
        let seen = Arc::clone(&embed_referer);
        move |request| {
            let referer = request
                .headers
                .get(header::REFERER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            *locked(&seen) = referer.clone();
            match referer {
                Some(_) => Reply::html(
                    "<html><body><script>\n\
                     window.streams = [ { name: 'Server1', active: false, url: '/playlist/900?cf=1' }, { name: 'Server2', active: true, url: '/playlist/900?cf=0' } ];\n\
                     window.masterPlaylist = { params: { 'token': 'tok-e2e', 'expires': '1900000000', 'asn': 'AS424242', 'cf': '1' }, url: '/playlist/900' };\n\
                     </script></body></html>",
                ),
                None => Reply::status(StatusCode::FORBIDDEN),
            }
        }
    });
    let _iframe = server.route("/it/iframe/abc", move |_| {
        Reply::html(format!(
            "<html><body><iframe src=\"{embed}\"></iframe></body></html>"
        ))
    });

    // The master playlist URL carries no `.m3u8` extension: only the forced
    // manifest hint can route this into the media pipeline.
    let master_query_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let master_referer_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let _master = server.route("/playlist/900", {
        let seen_query = Arc::clone(&master_query_seen);
        let seen_referer = Arc::clone(&master_referer_seen);
        move |request| {
            *locked(&seen_query) = Some(request.uri.query().unwrap_or_default().to_owned());
            *locked(&seen_referer) = request
                .headers
                .get(header::REFERER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            Reply::bytes(
                "application/vnd.apple.mpegurl",
                MASTER_PLAYLIST.as_bytes().to_vec(),
            )
        }
    });
    let _media_playlist = server.route("/sc/720.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            MEDIA_PLAYLIST.as_bytes().to_vec(),
        )
    });

    let key_hits = Arc::new(AtomicUsize::new(0));
    let _key = server.route("/sc/enc.key", {
        let hits = Arc::clone(&key_hits);
        move |_| {
            hits.fetch_add(1, Ordering::Relaxed);
            Reply::bytes("application/octet-stream", key.to_vec())
        }
    });
    let segment_zero = encrypted[0].clone();
    let segment_one = encrypted[1].clone();
    let _segment_zero = server.route("/sc/0.ts", move |_| {
        Reply::bytes("video/mp2t", segment_zero.clone())
    });
    let _segment_one = server.route("/sc/1.ts", move |_| {
        Reply::bytes("video/mp2t", segment_one.clone())
    });

    let watch = server.route("/it/watch/123", {
        let origin = origin.clone();
        move |_| Reply::html(watch_page(&origin, "/it/iframe/abc", "Test Movie"))
    });

    // The default engine registers the builtin plugins, so the watch URL is
    // resolved by the StreamingCommunity plugin without extra wiring.
    let engine =
        EngineHandle::start(EngineOptions::new(temp.path().join("queue.db"), dest)).await?;
    let mut events = engine.subscribe();
    let id = engine
        .add(AddDownload::new(Source::Http { url: watch }))
        .await?;
    wait_for_status(&mut events, id, Status::Completed).await?;

    let snapshot = engine.snapshot().await?;
    let dl = snapshot
        .downloads
        .iter()
        .find(|d| d.id == id)
        .ok_or("missing completed download")?;
    assert_eq!(dl.file_type, Some(FileType::Video));
    let completed = dl.completed_path.as_ref().ok_or("missing completed_path")?;
    // The resolved title plus the forced HLS extension name the output file.
    assert_eq!(
        completed.file_name().and_then(|name| name.to_str()),
        Some("Test Movie.ts")
    );
    let mut expected = Vec::new();
    for plain in plaintexts {
        expected.extend_from_slice(plain);
    }
    assert_eq!(fs::read(completed)?, expected);

    // The master playlist fetch carried the embed page as Referer and the
    // token parameters of the masterPlaylist object.
    let referer = locked(&master_referer_seen)
        .clone()
        .ok_or("master playlist was never fetched")?;
    assert_eq!(referer, format!("{origin}/embed/xyz"));
    let query = locked(&master_query_seen)
        .clone()
        .ok_or("master playlist query missing")?;
    let query = query_map(&query);
    assert_eq!(query.get("token").map(String::as_str), Some("tok-e2e"));
    assert_eq!(query.get("expires").map(String::as_str), Some("1900000000"));
    assert_eq!(query.get("asn").map(String::as_str), Some("AS424242"));
    assert_eq!(query.get("cf").map(String::as_str), Some("1"));
    // The embed fetch itself carried the iframe page as Referer.
    assert_eq!(
        locked(&embed_referer).as_deref(),
        Some(format!("{origin}/it/iframe/abc").as_str())
    );
    // The public AES key was still fetched for the decryption.
    assert!(key_hits.load(Ordering::Relaxed) >= 1);
    engine.shutdown().await?;
    Ok(())
}
#[tokio::test]
async fn streaming_community_inspection_keeps_selected_quality_across_token_refresh() -> TestResult
{
    let server = TestServer::start().await?;
    let temp = tempfile::tempdir()?;
    let dest = temp.path().join("downloads");
    fs::create_dir_all(&dest)?;

    let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
    let origin = Url::parse(&probe)?.origin().ascii_serialization();

    // Each resolution embeds a fresh token, mirroring the live expiry refresh.
    let embed_hits = Arc::new(AtomicUsize::new(0));
    let embed = {
        let hits = Arc::clone(&embed_hits);
        server.route("/embed/refresh", move |request| {
            if !request.headers.contains_key(header::REFERER) {
                return Reply::status(StatusCode::FORBIDDEN);
            }
            let token = if hits.fetch_add(1, Ordering::AcqRel) == 0 {
                "tok-old"
            } else {
                "tok-new"
            };
            Reply::html(format!(
                "<html><body><script>\n\
                 window.masterPlaylist = {{ params: {{ 'token': '{token}', 'expires': '1900000000' }}, url: '/playlist/refresh' }};\n\
                 </script></body></html>"
            ))
        })
    };
    let _iframe = server.route("/it/iframe/refresh", move |_| {
        Reply::html(format!(
            "<html><body><iframe src=\"{embed}\"></iframe></body></html>"
        ))
    });

    let master_tokens: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let _master = server.route("/playlist/refresh", {
        let seen = Arc::clone(&master_tokens);
        move |request| {
            let token = query_map(request.uri.query().unwrap_or_default())
                .remove("token")
                .unwrap_or_default();
            locked(&seen).push(token.clone());
            let master = format!(
                "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=2200000,RESOLUTION=1280x720\n\
/sc-refresh/720.m3u8?token={token}\n\
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=854x480\n\
/sc-refresh/480.m3u8?token={token}\n"
            );
            Reply::bytes("application/vnd.apple.mpegurl", master.into_bytes())
        }
    });

    let variant_480_tokens: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let _media_720 = server.route("/sc-refresh/720.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n/sc-refresh/720.ts\n#EXT-X-ENDLIST\n".to_vec(),
        )
    });
    let _media_480 = server.route("/sc-refresh/480.m3u8", {
        let seen = Arc::clone(&variant_480_tokens);
        move |request| {
            let token = query_map(request.uri.query().unwrap_or_default())
                .remove("token")
                .unwrap_or_default();
            locked(&seen).push(token);
            Reply::bytes(
                "application/vnd.apple.mpegurl",
                b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n/sc-refresh/480.ts\n#EXT-X-ENDLIST\n".to_vec(),
            )
        }
    });
    let high_hits = Arc::new(AtomicUsize::new(0));
    let _seg_720 = {
        let hits = Arc::clone(&high_hits);
        server.route("/sc-refresh/720.ts", move |_| {
            hits.fetch_add(1, Ordering::Relaxed);
            Reply::bytes("video/mp2t", b"WRONG_720".to_vec())
        })
    };
    let _seg_480 = server.route("/sc-refresh/480.ts", |_| {
        Reply::bytes("video/mp2t", b"SELECTED_480".to_vec())
    });

    let watch = server.route("/it/watch/777", {
        let origin = origin.clone();
        move |_| Reply::html(watch_page(&origin, "/it/iframe/refresh", "Refresh Movie"))
    });
    let watch_url = Url::parse(&watch)?;

    let engine =
        EngineHandle::start(EngineOptions::new(temp.path().join("queue.db"), dest)).await?;

    let inspected = engine
        .inspect_media_link(&watch_url, &CancellationToken::new())
        .await?
        .ok_or("expected watch page to resolve to a media manifest")?;
    assert_eq!(inspected.kind, MediaKind::Hls);
    assert_eq!(inspected.title, "Refresh Movie");
    assert_eq!(inspected.source_url, watch_url.as_str());
    assert!(
        inspected
            .resolved_url
            .as_deref()
            .is_some_and(|url| url.contains("token=tok-old")),
        "resolved_url: {:?}",
        inspected.resolved_url
    );
    let selected = inspected
        .formats
        .iter()
        .find(|format| format.height == Some(480))
        .ok_or("missing 480p format")?;
    let variant_uri = selected.url.clone().ok_or("missing 480p variant url")?;
    assert!(variant_uri.contains("token=tok-old"));
    assert_eq!(selected.preset.as_selector(), "480p");

    let mut req = AddDownload::new(Source::Hoster {
        url: watch_url.to_string(),
    });
    req.filename_hint = Some(inspected.suggested_filename.clone());
    req.media = Some(MediaRequest {
        kind: MediaKind::Hls,
        format_selector: Some(selected.preset.as_selector()),
        title: Some(inspected.title.clone()),
        variant_uri: Some(variant_uri),
        ..MediaRequest::default()
    });
    let mut events = engine.subscribe();
    let id = engine.add(req).await?;
    wait_for_status(&mut events, id, Status::Completed).await?;

    let completed = engine
        .snapshot()
        .await?
        .downloads
        .into_iter()
        .find(|download| download.id == id)
        .and_then(|download| download.completed_path)
        .ok_or("missing completed file")?;
    assert_eq!(
        completed.file_name().and_then(|name| name.to_str()),
        Some("Refresh Movie.ts")
    );
    assert_eq!(fs::read(completed)?, b"SELECTED_480");
    assert_eq!(high_hits.load(Ordering::Relaxed), 0);
    let tokens = locked(&variant_480_tokens).clone();
    assert!(tokens.iter().any(|token| token == "tok-old"));
    assert!(
        tokens.last().map(String::as_str) == Some("tok-new"),
        "expected refreshed variant token, saw {tokens:?}"
    );
    assert!(
        embed_hits.load(Ordering::Acquire) >= 2,
        "watch page should resolve at least twice"
    );
    engine.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn plain_http_download_stays_out_of_the_media_and_post_processing_paths() -> TestResult {
    let temp = tempfile::tempdir()?;
    let dest = temp.path().join("downloads");
    fs::create_dir_all(&dest)?;
    let server = TestServer::start().await?;
    // The `/file/...` path matches no builtin hoster plugin, so the transfer
    // must skip resolution and the media reroute entirely.
    let file = server.file(FileSpec::random(31, 64 * 1024).filename("plain-control.bin"));
    let expected = file.payload().bytes(0..file.payload().len());

    let engine =
        EngineHandle::start(EngineOptions::new(temp.path().join("queue.db"), dest)).await?;
    let mut events = engine.subscribe();
    let id = engine
        .add(AddDownload::new(Source::Http {
            url: file.url().to_owned(),
        }))
        .await?;

    let mut saw_post_processing = false;
    timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(EngineEvent::StatusChanged {
                    id: event_id,
                    status: Status::PostProcessing,
                }) if event_id == id => {
                    saw_post_processing = true;
                }
                Ok(EngineEvent::StatusChanged {
                    id: event_id,
                    status,
                }) if event_id == id && status == Status::Completed => break,
                Ok(EngineEvent::StatusChanged {
                    id: event_id,
                    status: Status::Failed { reason },
                }) if event_id == id => {
                    return Err(format!("plain download failed: {reason:?}").into());
                }
                Ok(_) => {}
                Err(error) => return Err(Box::new(error) as Box<dyn Error>),
            }
        }
        Ok::<_, Box<dyn Error>>(())
    })
    .await??;

    // A lone file with default settings has nothing to post-process: the
    // download must go straight to Completed.
    assert!(!saw_post_processing);
    let completed = engine
        .snapshot()
        .await?
        .downloads
        .into_iter()
        .find(|d| d.id == id)
        .and_then(|d| d.completed_path)
        .ok_or("missing final file")?;
    assert_eq!(fs::read(completed)?, expected);
    engine.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn season_selection_resolves_only_the_selected_episode_through_hls() -> TestResult {
    let server = TestServer::start().await?;
    let temp = tempfile::tempdir()?;
    let dest = temp.path().join("downloads");
    fs::create_dir_all(&dest)?;
    let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
    let origin = Url::parse(&probe)?.origin().ascii_serialization();

    let season_payload = serde_json::json!({
        "props": {
            "title": { "name": "Test Show" },
            "loadedSeason": {
                "number": 2,
                "episodes": [
                    { "id": 301, "number": 1, "name": "Pilot", "duration": 10 },
                    { "id": 302, "number": 2, "name": "Second", "duration": 11 }
                ]
            }
        }
    });
    let season_body = format!(
        "<html><body><div data-page=\"{}\"></div></body></html>",
        html_attr(&season_payload)
    );
    let _season = server.route("/it/titles/123-test-show/season-2/", move |_| {
        Reply::html(season_body.clone())
    });

    let watch_queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let watch_payload = serde_json::json!({
        "props": {
            "embedUrl": "/it/iframe/season",
            "scws_url": origin,
            "title": { "name": "Test Show" },
            "episode": {
                "id": 301,
                "name": "Pilot",
                "number": 1,
                "season": { "number": 2 }
            }
        }
    });
    let watch_body = format!(
        "<html><body><div data-page=\"{}\"></div></body></html>",
        html_attr(&watch_payload)
    );
    let _watch = {
        let queries = Arc::clone(&watch_queries);
        server.route("/it/watch/123", move |request| {
            locked(&queries).push(request.uri.query().unwrap_or_default().to_owned());
            Reply::html(watch_body.clone())
        })
    };
    let _iframe = server.route("/it/iframe/season", |_| {
        Reply::html("<html><body><iframe src=\"/embed/season\"></iframe></body></html>")
    });
    let _embed = server.route("/embed/season", |request| {
        if !request.headers.contains_key(header::REFERER) {
            return Reply::status(StatusCode::FORBIDDEN);
        }
        Reply::html(
            "<html><body><script>window.masterPlaylist = { url: '/playlist/season', token: 'season-token', expires: 1900000000 };</script></body></html>",
        )
    });
    let _master = server.route("/playlist/season", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720\n/sc/season/720.m3u8\n".to_vec(),
        )
    });
    let _media = server.route("/sc/season/720.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n/sc/season/0.ts\n#EXT-X-ENDLIST\n"
                .to_vec(),
        )
    });
    let _segment = server.route("/sc/season/0.ts", |_| {
        Reply::bytes("video/mp2t", b"SEASON-EPISODE".to_vec())
    });

    let engine =
        EngineHandle::start(EngineOptions::new(temp.path().join("queue.db"), dest)).await?;
    let season = engine
        .inspect_season(&Url::parse(&_season)?, &CancellationToken::new())
        .await?
        .ok_or("missing season inspection")?;
    let episode = season
        .episodes
        .iter()
        .find(|episode| episode.id == "301")
        .ok_or("missing selected episode")?;
    assert!(locked(&watch_queries).is_empty());

    let mut request = AddDownload::new(Source::Hoster {
        url: episode.watch_url.clone(),
    });
    request.filename_hint = Some(episode.filename.clone());
    request.output_filename = Some(episode.filename.clone());
    request.media = Some(MediaRequest {
        kind: MediaKind::Hls,
        format_selector: Some("best".to_owned()),
        title: Some(episode.name.clone()),
        ..MediaRequest::default()
    });
    let mut events = engine.subscribe();
    let id = engine.add(request).await?;
    wait_for_status(&mut events, id, Status::Completed).await?;

    let snapshot = engine.snapshot().await?;
    let download = snapshot
        .downloads
        .iter()
        .find(|download| download.id == id)
        .ok_or("missing selected download")?;
    assert!(matches!(download.source, Source::Hoster { .. }));
    let completed = download
        .completed_path
        .as_ref()
        .ok_or("missing completed episode")?;
    assert_eq!(
        completed.file_name().and_then(|name| name.to_str()),
        Some("Test Show S02E01 Pilot.ts")
    );
    assert_eq!(fs::read(completed)?, b"SEASON-EPISODE");
    let queries = locked(&watch_queries).clone();
    assert!(!queries.is_empty());
    assert!(queries.iter().all(|query| query.contains("e=301")));
    assert!(!queries.iter().any(|query| query.contains("e=302")));
    engine.shutdown().await?;
    Ok(())
}
