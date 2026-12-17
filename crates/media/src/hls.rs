use std::{
    collections::HashMap,
    fs,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use m3u8_rs::{
    AlternativeMedia, AlternativeMediaType, KeyMethod, MasterPlaylist, MediaPlaylist, Playlist,
    VariantStream,
};
use reqwest::{Client, Url, header::HeaderMap};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{
    FormatPreset, MediaError, MediaFormat, MediaInspection, MediaKind, MediaPhase, MediaWarning,
    ffmpeg,
    net::{BandwidthContext, ensure_filename, fetch_bytes, report_progress, title_from_url},
    track::{SegmentEncryption, SegmentSource, TrackDownload, TrackPlan, download_track},
    ts,
};

/// Parameters for executing a native HLS or DASH download into `ready_dir`.
pub(crate) struct NativeStreamJob<'a> {
    pub client: &'a Client,
    pub url: &'a Url,
    pub headers: &'a HeaderMap,
    pub working_dir: &'a Path,
    pub ready_dir: &'a Path,
    pub filename_hint: Option<&'a str>,
    pub format_selector: Option<&'a str>,
    pub variant_uri: Option<&'a str>,
    pub dash_video_id: Option<&'a str>,
    pub dash_audio_id: Option<&'a str>,
    pub concurrency: usize,
    pub bandwidth: &'a BandwidthContext,
    pub ffmpeg_bin: Option<&'a Path>,
    pub cancellation: &'a CancellationToken,
    pub progress: Option<&'a watch::Sender<ruscello_http::DownloadProgress>>,
    pub on_phase: &'a (dyn Fn(MediaPhase) + Send + Sync),
    pub on_warning: &'a (dyn Fn(MediaWarning) + Send + Sync),
}

/// Packaging summary probed from a media playlist.
#[derive(Debug, Clone, Copy)]
struct PlaylistProbe {
    is_fmp4: bool,
    valid: bool,
}

/// Resolved metadata for one HLS video variant used during inspection.
struct VariantMeta<'a> {
    variant: &'a VariantStream,
    resolved: Url,
    audio_url: Option<Url>,
    needs_merge: bool,
    video_fmp4: bool,
    playable: bool,
}

/// Inspects an HLS playlist URL (`.m3u8`) and returns selectable variants/formats.
pub(crate) async fn inspect(
    client: &Client,
    url: &Url,
    title_hint: Option<&str>,
    headers: &HeaderMap,
    ffmpeg_available: bool,
    cancellation: &CancellationToken,
) -> Result<MediaInspection, MediaError> {
    let bytes = fetch_bytes(client, url, headers, None, cancellation).await?;
    let playlist = parse_playlist(&bytes)?;
    let title = title_hint
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| title_from_url(url));

    let (formats, default_ext) = match playlist {
        Playlist::MasterPlaylist(master) => {
            let variants = video_variants(&master);
            let mut probes = HashMap::new();
            let mut metas = Vec::with_capacity(variants.len());
            for variant in &variants {
                let Ok(resolved) = join_url(url, &variant.uri) else {
                    continue;
                };
                let video_probe =
                    probe_media_playlist(client, &resolved, headers, cancellation, &mut probes)
                        .await;
                let audio_raw = variant_audio_raw(&master, variant);
                let audio_url = audio_raw.and_then(|raw| join_url(url, raw).ok());
                let audio_probe = if let Some(ref audio_url) = audio_url {
                    Some(
                        probe_media_playlist(client, audio_url, headers, cancellation, &mut probes)
                            .await,
                    )
                } else {
                    None
                };
                if cancellation.is_cancelled() {
                    return Err(MediaError::Cancelled);
                }
                let needs_merge = audio_url.is_some();
                let native_ts = needs_merge
                    && video_probe.valid
                    && !video_probe.is_fmp4
                    && audio_probe.is_some_and(|probe| probe.valid && !probe.is_fmp4);
                let playable = !needs_merge || ffmpeg_available || native_ts;
                metas.push(VariantMeta {
                    variant,
                    resolved,
                    audio_url,
                    needs_merge,
                    video_fmp4: video_probe.is_fmp4,
                    playable,
                });
            }

            if !variants.is_empty() && metas.iter().all(|meta| !meta.playable) {
                return Err(MediaError::FfmpegRequired);
            }

            let mut formats = Vec::new();
            if let Some(display) = metas.iter().find(|meta| meta.playable) {
                formats.push(MediaFormat {
                    id: "best".to_owned(),
                    label: "Best (Auto)".to_owned(),
                    preset: FormatPreset::Best,
                    ext: variant_ext(display, ffmpeg_available),
                    height: display.variant.resolution.map(|r| r.height as u32),
                    width: display.variant.resolution.map(|r| r.width as u32),
                    bandwidth_bps: Some(display.variant.bandwidth),
                    filesize: None,
                    vcodec: display.variant.codecs.clone(),
                    acodec: None,
                    has_video: true,
                    has_audio: true,
                    needs_merge: display.needs_merge,
                    url: Some(display.resolved.as_str().to_owned()),
                    audio_url: display.audio_url.as_ref().map(|u| u.as_str().to_owned()),
                    audio_format_id: display.variant.audio.clone(),
                    headers: Vec::new(),
                });
            }

            for meta in &metas {
                if !meta.playable {
                    continue;
                }
                let variant = meta.variant;
                let height = variant.resolution.map(|r| r.height as u32);
                let width = variant.resolution.map(|r| r.width as u32);
                let mbps = variant.bandwidth as f64 / 1_000_000.0;
                let res_label = match (width, height) {
                    (Some(_), Some(h)) => format!("{h}p ({mbps:.1} Mbps)"),
                    _ => format!("{mbps:.1} Mbps"),
                };
                formats.push(MediaFormat {
                    id: meta.resolved.as_str().to_owned(),
                    label: res_label,
                    preset: height.map_or(
                        FormatPreset::FormatId(meta.resolved.as_str().to_owned()),
                        FormatPreset::MaxHeight,
                    ),
                    ext: variant_ext(meta, ffmpeg_available),
                    height,
                    width,
                    bandwidth_bps: Some(variant.bandwidth),
                    filesize: None,
                    vcodec: variant.codecs.clone(),
                    acodec: None,
                    has_video: true,
                    has_audio: true,
                    needs_merge: meta.needs_merge,
                    url: Some(meta.resolved.as_str().to_owned()),
                    audio_url: meta.audio_url.as_ref().map(|u| u.as_str().to_owned()),
                    audio_format_id: variant.audio.clone(),
                    headers: Vec::new(),
                });
            }

            if let Some((raw_uri, rendition)) = audio_selection(&master)
                && let Ok(audio_url) = join_url(url, raw_uri)
            {
                let audio_probe =
                    probe_media_playlist(client, &audio_url, headers, cancellation, &mut probes)
                        .await;
                if cancellation.is_cancelled() {
                    return Err(MediaError::Cancelled);
                }
                let ext = if audio_probe.is_fmp4 { "m4a" } else { "ts" };
                formats.push(MediaFormat {
                    id: "audio".to_owned(),
                    label: rendition.map_or_else(
                        || "Audio Only".to_owned(),
                        |audio| format!("Audio Only ({})", audio.name),
                    ),
                    preset: FormatPreset::AudioOnly { mp3: false },
                    ext: ext.to_owned(),
                    height: None,
                    width: None,
                    bandwidth_bps: None,
                    filesize: None,
                    vcodec: None,
                    acodec: None,
                    has_video: false,
                    has_audio: true,
                    needs_merge: false,
                    url: Some(audio_url.as_str().to_owned()),
                    audio_url: None,
                    audio_format_id: rendition.map(|audio| audio.group_id.clone()),
                    headers: Vec::new(),
                });
            }

            if formats.is_empty() {
                return Err(MediaError::NoSuitableFormat);
            }
            let ext = formats
                .first()
                .map_or_else(|| "ts".to_owned(), |f| f.ext.clone());
            (formats, ext)
        }
        Playlist::MediaPlaylist(media) => {
            let uses_fmp4 = media.segments.iter().any(|s| s.map.is_some());
            let ext = if uses_fmp4 { "mp4" } else { "ts" };
            (
                vec![MediaFormat {
                    id: "best".to_owned(),
                    label: "Best (Stream)".to_owned(),
                    preset: FormatPreset::Best,
                    ext: ext.to_owned(),
                    height: None,
                    width: None,
                    bandwidth_bps: None,
                    filesize: None,
                    vcodec: None,
                    acodec: None,
                    has_video: true,
                    has_audio: true,
                    needs_merge: false,
                    url: Some(url.as_str().to_owned()),
                    audio_url: None,
                    audio_format_id: None,
                    headers: Vec::new(),
                }],
                ext.to_owned(),
            )
        }
    };

    Ok(MediaInspection {
        source_url: url.as_str().to_owned(),
        resolved_url: None,
        kind: MediaKind::Hls,
        title: title.clone(),
        suggested_filename: ensure_filename(&title, &default_ext),
        ffmpeg_available,
        formats,
        playlist_title: None,
        playlist_items: Vec::new(),
    })
}

fn variant_ext(meta: &VariantMeta<'_>, ffmpeg_available: bool) -> String {
    if meta.needs_merge {
        if ffmpeg_available { "mp4" } else { "ts" }.to_owned()
    } else if meta.video_fmp4 {
        "mp4".to_owned()
    } else {
        "ts".to_owned()
    }
}

async fn probe_media_playlist(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    cancellation: &CancellationToken,
    cache: &mut HashMap<String, PlaylistProbe>,
) -> PlaylistProbe {
    let key = url.as_str().to_owned();
    if let Some(probe) = cache.get(&key) {
        return *probe;
    }
    let probe = match fetch_bytes(client, url, headers, None, cancellation).await {
        Ok(bytes) => match parse_playlist(&bytes) {
            Ok(Playlist::MediaPlaylist(media)) => PlaylistProbe {
                is_fmp4: media.segments.iter().any(|seg| seg.map.is_some()),
                valid: !media.segments.is_empty(),
            },
            Ok(Playlist::MasterPlaylist(_)) => PlaylistProbe {
                is_fmp4: false,
                valid: false,
            },
            Err(error) => {
                tracing::debug!(%error, %url, "could not probe HLS media playlist");
                PlaylistProbe {
                    is_fmp4: false,
                    valid: false,
                }
            }
        },
        Err(error) => {
            tracing::debug!(%error, %url, "could not fetch HLS media playlist for probe");
            PlaylistProbe {
                is_fmp4: false,
                valid: false,
            }
        }
    };
    cache.insert(key, probe);
    probe
}

fn variant_audio_raw<'a>(
    master: &'a MasterPlaylist,
    variant: &'a VariantStream,
) -> Option<&'a str> {
    variant
        .audio
        .as_deref()
        .and_then(|group| find_audio_uri(&master.alternatives, group))
}

/// Downloads an HLS stream (master or media playlist), handling AES-128 decryption, resume, and concatenation.
pub(crate) async fn download(job: NativeStreamJob<'_>) -> Result<PathBuf, MediaError> {
    let bytes = fetch_bytes(job.client, job.url, job.headers, None, job.cancellation).await?;
    let root_playlist = parse_playlist(&bytes)?;

    let preset = job
        .format_selector
        .map(FormatPreset::parse)
        .unwrap_or_default();
    let master = match &root_playlist {
        Playlist::MasterPlaylist(master) => Some(master),
        Playlist::MediaPlaylist(_) => None,
    };

    let (mut video_url, audio_url) = match &root_playlist {
        Playlist::MasterPlaylist(master) => {
            select_master_streams(job.url, master, &preset, job.variant_uri)?
        }
        Playlist::MediaPlaylist(_) => (job.url.clone(), None),
    };

    let mut video_bytes = if video_url == *job.url {
        bytes
    } else {
        fetch_bytes(job.client, &video_url, job.headers, None, job.cancellation).await?
    };
    let video_media = expect_media_playlist(parse_playlist(&video_bytes)?, "selected variant")?;
    let mut video_plan = build_track_plan(&video_url, &video_media)?;

    let mut audio_plan = if let Some(ref a_url) = audio_url
        && !matches!(preset, FormatPreset::AudioOnly { .. })
    {
        let audio_bytes =
            fetch_bytes(job.client, a_url, job.headers, None, job.cancellation).await?;
        let audio_media = expect_media_playlist(parse_playlist(&audio_bytes)?, "audio rendition")?;
        Some((a_url.clone(), build_track_plan(a_url, &audio_media)?))
    } else {
        None
    };

    let native_ts_possible = audio_plan.is_some()
        && video_plan.init.is_none()
        && audio_plan
            .as_ref()
            .is_some_and(|(_, plan)| plan.init.is_none());

    if audio_plan.is_some() && job.ffmpeg_bin.is_none() && !native_ts_possible {
        // The selected variant cannot be natively remuxed (usually fMP4).
        // Fall back to a variant that already carries audio if one exists,
        // instead of silently writing a video-only file.
        let Some(fallback_url) = master
            .and_then(|master| select_muxed_fallback(job.url, master, &preset, job.variant_uri))
        else {
            return Err(MediaError::FfmpegRequired);
        };
        (job.on_warning)(MediaWarning::FfmpegMissingMuxedFallback);
        tracing::debug!(
            requested = %video_url,
            selected = %fallback_url,
            "ffmpeg unavailable for separate audio; using muxed HLS variant"
        );
        video_url = fallback_url;
        video_bytes =
            fetch_bytes(job.client, &video_url, job.headers, None, job.cancellation).await?;
        let video_media = expect_media_playlist(parse_playlist(&video_bytes)?, "fallback variant")?;
        video_plan = build_track_plan(&video_url, &video_media)?;
        audio_plan = None;
    }

    let base_name = job
        .filename_hint
        .map(str::to_owned)
        .unwrap_or_else(|| title_from_url(job.url));
    fs::create_dir_all(job.ready_dir)?;

    let staging_root = job.working_dir.join("hls");
    fs::create_dir_all(&staging_root)?;

    let video_bytes_acc = Arc::new(AtomicU64::new(0));
    let audio_bytes_acc = Arc::new(AtomicU64::new(0));

    let v_progress: Arc<dyn Fn(u64, Option<u64>) + Send + Sync> = {
        let sender = job.progress.cloned();
        let v_acc = video_bytes_acc.clone();
        let a_acc = audio_bytes_acc.clone();
        Arc::new(move |done, total| {
            v_acc.store(done, Ordering::Relaxed);
            let combined = done + a_acc.load(Ordering::Relaxed);
            report_progress(sender.as_ref(), combined, total);
        })
    };

    if let Some((_, a_plan)) = audio_plan.as_ref() {
        let video_concat = staging_root.join("video-track.bin");
        let audio_concat = staging_root.join("audio-track.bin");

        download_track(TrackDownload {
            client: job.client,
            headers: job.headers,
            plan: &video_plan,
            staging_dir: &staging_root.join("video"),
            output_file: &video_concat,
            concurrency: job.concurrency,
            bandwidth: job.bandwidth,
            cancellation: job.cancellation,
            progress: v_progress.clone(),
        })
        .await?;

        let a_progress: Arc<dyn Fn(u64, Option<u64>) + Send + Sync> = {
            let sender = job.progress.cloned();
            let v_acc = video_bytes_acc.clone();
            let a_acc = audio_bytes_acc.clone();
            Arc::new(move |done, _| {
                a_acc.store(done, Ordering::Relaxed);
                let combined = v_acc.load(Ordering::Relaxed) + done;
                report_progress(sender.as_ref(), combined, None);
            })
        };

        download_track(TrackDownload {
            client: job.client,
            headers: job.headers,
            plan: a_plan,
            staging_dir: &staging_root.join("audio"),
            output_file: &audio_concat,
            concurrency: job.concurrency,
            bandwidth: job.bandwidth,
            cancellation: job.cancellation,
            progress: a_progress,
        })
        .await?;

        (job.on_phase)(MediaPhase::PostProcessing);
        if let Some(ffmpeg_bin) = job.ffmpeg_bin {
            let ready_path = job.ready_dir.join(ensure_filename(&base_name, "mp4"));
            let remux_result = ffmpeg::remux_av(
                ffmpeg_bin,
                &video_concat,
                &audio_concat,
                &ready_path,
                job.cancellation,
            )
            .await;
            let _ = fs::remove_file(&video_concat);
            let _ = fs::remove_file(&audio_concat);
            remux_result?;
            return Ok(ready_path);
        }

        let ready_path = job.ready_dir.join(ensure_filename(&base_name, "ts"));
        let remux_result = ts::remux_ts_files(&video_concat, &audio_concat, &ready_path);
        let _ = fs::remove_file(&video_concat);
        let _ = fs::remove_file(&audio_concat);
        match remux_result {
            Ok(()) => {
                (job.on_warning)(MediaWarning::FfmpegMissingNativeMerge);
                Ok(ready_path)
            }
            Err(error) => {
                let fallback_url = master.and_then(|master| {
                    select_muxed_fallback(job.url, master, &preset, job.variant_uri)
                });
                let Some(fallback_url) = fallback_url else {
                    return Err(match error {
                        MediaError::UnsupportedManifest(_) | MediaError::ManifestParse(_) => {
                            MediaError::FfmpegRequired
                        }
                        other => other,
                    });
                };
                tracing::debug!(
                    %error,
                    requested = %video_url,
                    selected = %fallback_url,
                    "native MPEG-TS remux failed; using muxed HLS variant"
                );
                (job.on_warning)(MediaWarning::FfmpegMissingMuxedFallback);
                video_url = fallback_url;
                let fallback_bytes =
                    fetch_bytes(job.client, &video_url, job.headers, None, job.cancellation)
                        .await?;
                let fallback_media =
                    expect_media_playlist(parse_playlist(&fallback_bytes)?, "fallback variant")?;
                let fallback_plan = build_track_plan(&video_url, &fallback_media)?;
                let ext = if fallback_plan.init.is_some() {
                    "mp4"
                } else {
                    "ts"
                };
                let fallback_path = job.ready_dir.join(ensure_filename(&base_name, ext));
                audio_bytes_acc.store(0, Ordering::Relaxed);
                download_track(TrackDownload {
                    client: job.client,
                    headers: job.headers,
                    plan: &fallback_plan,
                    staging_dir: &staging_root.join("fallback"),
                    output_file: &fallback_path,
                    concurrency: job.concurrency,
                    bandwidth: job.bandwidth,
                    cancellation: job.cancellation,
                    progress: v_progress,
                })
                .await?;
                Ok(fallback_path)
            }
        }
    } else {
        let uses_fmp4 = video_plan.init.is_some();
        let ext = if matches!(preset, FormatPreset::AudioOnly { .. }) {
            if uses_fmp4 { "m4a" } else { "ts" }
        } else if uses_fmp4 {
            "mp4"
        } else {
            "ts"
        };
        let ready_path = job.ready_dir.join(ensure_filename(&base_name, ext));
        download_track(TrackDownload {
            client: job.client,
            headers: job.headers,
            plan: &video_plan,
            staging_dir: &staging_root.join("video"),
            output_file: &ready_path,
            concurrency: job.concurrency,
            bandwidth: job.bandwidth,
            cancellation: job.cancellation,
            progress: v_progress,
        })
        .await?;
        Ok(ready_path)
    }
}

fn expect_media_playlist(playlist: Playlist, context: &str) -> Result<MediaPlaylist, MediaError> {
    match playlist {
        Playlist::MediaPlaylist(media) => Ok(media),
        Playlist::MasterPlaylist(_) => Err(MediaError::ManifestParse(format!(
            "expected HLS media playlist for {context}"
        ))),
    }
}

fn parse_playlist(bytes: &[u8]) -> Result<Playlist, MediaError> {
    m3u8_rs::parse_playlist_res(bytes)
        .map_err(|error| MediaError::ManifestParse(format!("invalid M3U8 playlist: {error}")))
}

fn find_audio_uri<'a>(
    alternatives: &'a [m3u8_rs::AlternativeMedia],
    group_id: &str,
) -> Option<&'a str> {
    alternatives
        .iter()
        .find(|alt| {
            alt.media_type == AlternativeMediaType::Audio
                && alt.group_id == group_id
                && alt.default
                && alt.uri.is_some()
        })
        .or_else(|| {
            alternatives.iter().find(|alt| {
                alt.media_type == AlternativeMediaType::Audio
                    && alt.group_id == group_id
                    && alt.uri.is_some()
            })
        })
        .and_then(|alt| alt.uri.as_deref())
}

fn playable(variant: &VariantStream) -> bool {
    !variant.is_i_frame && !variant.uri.trim().is_empty()
}

fn is_audio_only(variant: &VariantStream) -> bool {
    variant.resolution.is_none()
        && variant.video.is_none()
        && variant
            .codecs
            .as_deref()
            .filter(|codecs| !codecs.trim().is_empty())
            .is_some_and(|codecs| {
                codecs.split(',').all(|codec| {
                    let family = codec.trim().split('.').next().unwrap_or_default();
                    matches!(
                        family,
                        "mp4a"
                            | "ac-3"
                            | "ec-3"
                            | "ac-4"
                            | "alac"
                            | "flac"
                            | "fLaC"
                            | "opus"
                            | "Opus"
                            | "mp3"
                            | "vorbis"
                    )
                })
            })
}

fn video_variants(master: &MasterPlaylist) -> Vec<&VariantStream> {
    let mut variants: Vec<_> = master
        .variants
        .iter()
        .filter(|variant| playable(variant) && !is_audio_only(variant))
        .collect();
    variants.sort_by_key(|variant| {
        std::cmp::Reverse((
            variant.resolution.map_or(0, |r| r.height),
            variant.bandwidth,
        ))
    });
    variants
}

fn audio_selection(master: &MasterPlaylist) -> Option<(&str, Option<&AlternativeMedia>)> {
    master
        .alternatives
        .iter()
        .filter(|audio| audio.media_type == AlternativeMediaType::Audio)
        .filter_map(|audio| audio.uri.as_deref().map(|uri| (uri, audio)))
        .min_by_key(|(_, audio)| !audio.default)
        .map(|(uri, audio)| (uri, Some(audio)))
        .or_else(|| {
            master
                .variants
                .iter()
                .filter(|variant| playable(variant) && is_audio_only(variant))
                .max_by_key(|variant| variant.bandwidth)
                .map(|variant| (variant.uri.as_str(), None))
        })
}

/// Finds a variant matching an explicit selector or persisted variant URI.
///
/// Exact raw/resolved matches win. After a token refresh the same variant keeps
/// its path and host while query parameters change, so a unique path match
/// (ignoring query and fragment) is accepted instead.
fn find_variant<'a>(
    base_url: &Url,
    variants: &[&'a VariantStream],
    target: &str,
) -> Option<&'a VariantStream> {
    if let Some(variant) = variants.iter().copied().find(|variant| {
        variant.uri == target
            || base_url
                .join(&variant.uri)
                .is_ok_and(|resolved| resolved.as_str() == target)
    }) {
        return Some(variant);
    }
    let target_url = Url::parse(target).ok()?;
    let mut matches = variants.iter().copied().filter(|variant| {
        base_url.join(&variant.uri).is_ok_and(|resolved| {
            resolved.path() == target_url.path() && resolved.host_str() == target_url.host_str()
        })
    });
    let matched = matches.next()?;
    // Ambiguous path-only matches (for example several variants differing only
    // in their query string) fall back to the preset instead of guessing.
    matches.next().is_none().then_some(matched)
}

fn select_master_streams(
    base_url: &Url,
    master: &m3u8_rs::MasterPlaylist,
    preset: &FormatPreset,
    explicit_variant_uri: Option<&str>,
) -> Result<(Url, Option<Url>), MediaError> {
    if matches!(preset, FormatPreset::AudioOnly { .. })
        && let Some((uri, _)) = audio_selection(master)
    {
        return Ok((join_url(base_url, uri)?, None));
    }

    let variants = video_variants(master);

    if let Some(target) = explicit_variant_uri
        && let Some(variant) = find_variant(base_url, &variants, target)
    {
        return resolve_variant_pair(base_url, master, variant);
    }

    let chosen = match preset {
        FormatPreset::Best => variants.first().copied(),
        FormatPreset::MaxHeight(max_h) => {
            let cap = *max_h as u64;
            let selected = variants
                .iter()
                .find(|v| v.resolution.is_some_and(|r| r.height <= cap))
                .or_else(|| variants.last())
                .copied();
            if let Some(variant) = selected
                && variant.resolution.is_none_or(|r| r.height > cap)
            {
                tracing::warn!(requested_height = cap, available_height = ?variant.resolution.map(|r| r.height), "HLS playlist offers no video at a confirmed height within the requested limit");
            }
            selected
        }
        FormatPreset::FormatId(id) => {
            find_variant(base_url, &variants, id).or_else(|| variants.first().copied())
        }
        FormatPreset::AudioOnly { .. } => None,
    }
    .ok_or(MediaError::NoSuitableFormat)?;

    resolve_variant_pair(base_url, master, chosen)
}

fn select_muxed_fallback(
    base_url: &Url,
    master: &m3u8_rs::MasterPlaylist,
    preset: &FormatPreset,
    explicit_variant_uri: Option<&str>,
) -> Option<Url> {
    let muxed: Vec<&VariantStream> = video_variants(master)
        .into_iter()
        .filter(|variant| variant_audio_raw(master, variant).is_none())
        .collect();
    if muxed.is_empty() {
        return None;
    }
    if let Some(target) = explicit_variant_uri
        && let Some(variant) = find_variant(base_url, &muxed, target)
    {
        return join_url(base_url, &variant.uri).ok();
    }
    let chosen = match preset {
        FormatPreset::Best | FormatPreset::AudioOnly { .. } => muxed[0],
        FormatPreset::MaxHeight(max_h) => {
            let cap = *max_h as u64;
            muxed
                .iter()
                .copied()
                .find(|variant| variant.resolution.is_some_and(|r| r.height <= cap))
                .unwrap_or_else(|| muxed.last().copied().unwrap_or(muxed[0]))
        }
        FormatPreset::FormatId(id) => find_variant(base_url, &muxed, id).unwrap_or(muxed[0]),
    };
    join_url(base_url, &chosen.uri).ok()
}

fn resolve_variant_pair(
    base_url: &Url,
    master: &m3u8_rs::MasterPlaylist,
    variant: &m3u8_rs::VariantStream,
) -> Result<(Url, Option<Url>), MediaError> {
    let video = join_url(base_url, &variant.uri)?;
    let audio = variant
        .audio
        .as_deref()
        .and_then(|group| find_audio_uri(&master.alternatives, group))
        .map(|raw| join_url(base_url, raw))
        .transpose()?;
    Ok((video, audio))
}

fn build_track_plan(base_url: &Url, media: &MediaPlaylist) -> Result<TrackPlan, MediaError> {
    if media.segments.is_empty() {
        return Err(MediaError::UnsupportedManifest(
            "HLS playlist contains no segments".to_owned(),
        ));
    }
    let mut current_key: Option<m3u8_rs::Key> = None;
    let mut current_map: Option<m3u8_rs::Map> = None;
    let mut next_offset: u64 = 0;

    let mut init_source = None;
    let mut segments = Vec::with_capacity(media.segments.len());

    for (idx, seg) in media.segments.iter().enumerate() {
        if let Some(ref map) = seg.map {
            current_map = Some(map.clone());
            if init_source.is_none() {
                let map_url = join_url(base_url, &map.uri)?;
                let range = map.byte_range.as_ref().map(|br| {
                    let start = br.offset.unwrap_or(0);
                    start..start + br.length
                });
                init_source = Some(SegmentSource {
                    url: map_url,
                    range,
                    encryption: SegmentEncryption::None,
                });
            }
        }
        let _ = &current_map;

        if let Some(ref key) = seg.key {
            current_key = Some(key.clone());
        }

        let seg_url = join_url(base_url, &seg.uri)?;
        let range: Option<Range<u64>> = seg.byte_range.as_ref().map(|br| {
            let start = br.offset.unwrap_or(next_offset);
            let end = start + br.length;
            next_offset = end;
            start..end
        });

        let encryption = match current_key.as_ref().map(|k| &k.method) {
            None | Some(KeyMethod::None) => SegmentEncryption::None,
            Some(KeyMethod::AES128) => {
                let key = current_key.as_ref().ok_or_else(|| {
                    MediaError::Decryption("missing AES-128 key declaration".to_owned())
                })?;
                let key_uri = key.uri.as_deref().ok_or_else(|| {
                    MediaError::Decryption("AES-128 key missing URI attribute".to_owned())
                })?;
                let key_url = join_url(base_url, key_uri)?;
                let seq = (media.media_sequence as u128) + (idx as u128);
                let iv = parse_iv(key.iv.as_deref(), seq)?;
                SegmentEncryption::Aes128 { key_url, iv }
            }
            Some(KeyMethod::SampleAES) => {
                return Err(MediaError::UnsupportedManifest(
                    "SAMPLE-AES encrypted HLS streams are not supported".to_owned(),
                ));
            }
            Some(KeyMethod::Other(method)) => {
                return Err(MediaError::UnsupportedManifest(format!(
                    "unsupported HLS encryption method: {method}"
                )));
            }
        };

        segments.push(SegmentSource {
            url: seg_url,
            range,
            encryption,
        });
    }

    Ok(TrackPlan {
        key: base_url.as_str().to_owned(),
        init: init_source,
        segments,
        estimated_bytes: None,
    })
}

fn parse_iv(iv_attr: Option<&str>, sequence: u128) -> Result<[u8; 16], MediaError> {
    let Some(raw) = iv_attr else {
        return Ok(sequence.to_be_bytes());
    };
    let trimmed = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or(raw.trim());
    if trimmed.len() > 32 {
        return Err(MediaError::Decryption(format!(
            "invalid HLS AES-128 IV: {raw}"
        )));
    }
    let padded = format!("{trimmed:0>32}");
    let decoded = hex::decode(padded)
        .map_err(|_| MediaError::Decryption(format!("invalid hex in HLS IV: {raw}")))?;
    decoded
        .try_into()
        .map_err(|_| MediaError::Decryption("HLS AES-128 IV must be 16 bytes".to_owned()))
}

fn join_url(base: &Url, relative: &str) -> Result<Url, MediaError> {
    let joined = base
        .join(relative.trim())
        .map_err(|_| MediaError::InvalidUrl(relative.to_owned()))?;
    if !matches!(joined.scheme(), "http" | "https") {
        return Err(MediaError::InvalidUrl(joined.as_str().to_owned()));
    }
    Ok(joined)
}

#[cfg(feature = "fuzzing")]
pub(crate) fn fuzz_parse(input: &[u8]) {
    let _ = parse_playlist(input);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_cap_excludes_audio_only_variants_without_advertised_heights() -> Result<(), MediaError>
    {
        let url = Url::parse("https://example.test/master.m3u8")
            .map_err(|error| MediaError::ManifestParse(error.to_string()))?;
        let Playlist::MasterPlaylist(master) = parse_playlist(
            br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=900000,CODECS="avc1.42e01e,mp4a.40.2"
large.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=300000,CODECS="avc1.42e015,mp4a.40.2"
small.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS="mp4a.40.2"
audio.m3u8
"#,
        )?
        else {
            panic!("expected HLS master")
        };
        let (capped, _) =
            select_master_streams(&url, &master, &FormatPreset::MaxHeight(360), None)?;
        assert_eq!(capped.path(), "/small.m3u8");
        let (audio, _) =
            select_master_streams(&url, &master, &FormatPreset::AudioOnly { mp3: false }, None)?;
        assert_eq!(audio.path(), "/audio.m3u8");
        Ok(())
    }

    #[test]
    fn refreshed_variant_token_matches_by_path_for_variant_uri_and_format_id()
    -> Result<(), MediaError> {
        let base = Url::parse("https://cdn.example/master.m3u8?token=NEW")
            .map_err(|error| MediaError::ManifestParse(error.to_string()))?;
        let Playlist::MasterPlaylist(master) = parse_playlist(
            br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="Italian",DEFAULT=YES,URI="audio.m3u8?token=NEW"
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO="audio"
video/1080.m3u8?token=NEW
#EXT-X-STREAM-INF:BANDWIDTH=2200000,RESOLUTION=1280x720,AUDIO="audio"
video/720.m3u8?token=NEW
"#,
        )?
        else {
            panic!("expected HLS master")
        };
        let old_720 = "https://cdn.example/video/720.m3u8?token=OLD";
        let (video, audio) =
            select_master_streams(&base, &master, &FormatPreset::Best, Some(old_720))?;
        assert_eq!(
            video.as_str(),
            "https://cdn.example/video/720.m3u8?token=NEW"
        );
        assert_eq!(
            audio.map(|url| url.to_string()),
            Some("https://cdn.example/audio.m3u8?token=NEW".to_owned())
        );

        let (video, audio) = select_master_streams(
            &base,
            &master,
            &FormatPreset::FormatId(old_720.to_owned()),
            None,
        )?;
        assert_eq!(
            video.as_str(),
            "https://cdn.example/video/720.m3u8?token=NEW"
        );
        assert!(audio.is_some());
        Ok(())
    }

    #[test]
    fn muxed_fallback_matches_refreshed_token_and_does_not_guess_ambiguous_paths()
    -> Result<(), MediaError> {
        let base = Url::parse("https://cdn.example/master.m3u8?token=NEW")
            .map_err(|error| MediaError::ManifestParse(error.to_string()))?;
        let Playlist::MasterPlaylist(master) = parse_playlist(
            br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080
mux/1080.m3u8?token=NEW
#EXT-X-STREAM-INF:BANDWIDTH=2200000,RESOLUTION=1280x720
mux/720.m3u8?token=NEW
"#,
        )?
        else {
            panic!("expected HLS master")
        };
        let old_720 = "https://cdn.example/mux/720.m3u8?token=OLD";
        let selected = select_muxed_fallback(
            &base,
            &master,
            &FormatPreset::MaxHeight(1080),
            Some(old_720),
        )
        .ok_or(MediaError::NoSuitableFormat)?;
        assert_eq!(
            selected.as_str(),
            "https://cdn.example/mux/720.m3u8?token=NEW"
        );

        let selected = select_muxed_fallback(
            &base,
            &master,
            &FormatPreset::FormatId(old_720.to_owned()),
            None,
        )
        .ok_or(MediaError::NoSuitableFormat)?;
        assert_eq!(
            selected.as_str(),
            "https://cdn.example/mux/720.m3u8?token=NEW"
        );

        let Playlist::MasterPlaylist(ambiguous) = parse_playlist(
            br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080
same/video.m3u8?quality=a
#EXT-X-STREAM-INF:BANDWIDTH=2200000,RESOLUTION=1280x720
same/video.m3u8?quality=b
"#,
        )?
        else {
            panic!("expected HLS master")
        };
        let selected = select_muxed_fallback(
            &base,
            &ambiguous,
            &FormatPreset::MaxHeight(720),
            Some("https://cdn.example/same/video.m3u8?quality=old"),
        )
        .ok_or(MediaError::NoSuitableFormat)?;
        assert_eq!(
            selected.as_str(),
            "https://cdn.example/same/video.m3u8?quality=b"
        );
        Ok(())
    }

    #[test]
    fn tolerates_forced_attribute_on_audio_renditions() -> Result<(), MediaError> {
        let Playlist::MasterPlaylist(master) = parse_playlist(
            br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="Italian",DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,LANGUAGE="ita",URI="https://vixcloud.cc/playlist/1?type=audio&rendition=ita"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English [CC]",DEFAULT=NO,FORCED=NO,LANGUAGE="eng",URI="https://vixcloud.cc/playlist/1?type=subtitle&rendition=eng"
#EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=1280x720,AUDIO="audio",SUBTITLES="subs"
https://vixcloud.cc/playlist/1?type=video&rendition=720p
"#,
        )?
        else {
            panic!("expected HLS master")
        };
        let (uri, rendition) = audio_selection(&master).ok_or(MediaError::NoSuitableFormat)?;
        assert!(uri.contains("type=audio"));
        assert_eq!(rendition.map(|audio| audio.name.as_str()), Some("Italian"));
        let variant = video_variants(&master)
            .first()
            .copied()
            .ok_or(MediaError::NoSuitableFormat)?;
        assert!(variant_audio_raw(&master, variant).is_some_and(|uri| uri.contains("type=audio")));
        Ok(())
    }

    #[test]
    fn alternate_audio_selection_uses_the_declared_default() -> Result<(), MediaError> {
        let Playlist::MasterPlaylist(master) = parse_playlist(
            br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English",DEFAULT=NO,URI="english.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Italian",DEFAULT=YES,URI="italian.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=300000,AUDIO="a",RESOLUTION=320x180
video.m3u8
"#,
        )?
        else {
            panic!("expected HLS master")
        };
        let (path, rendition) = audio_selection(&master).ok_or(MediaError::NoSuitableFormat)?;
        assert_eq!(path, "italian.m3u8");
        assert_eq!(rendition.map(|audio| audio.name.as_str()), Some("Italian"));
        Ok(())
    }
}
