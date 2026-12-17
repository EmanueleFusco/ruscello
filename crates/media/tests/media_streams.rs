use std::{
    error::Error,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use aes::cipher::{BlockModeEncrypt as _, KeyIvInit as _, block_padding::Pkcs7};
use flate2::{Compression, write::GzEncoder};
use reqwest::{
    StatusCode, Url,
    header::{COOKIE, HeaderMap, HeaderValue},
};
use ruscello_http::{DownloadProgress, HttpDownloader};
use ruscello_media::{
    BandwidthContext, MediaEngine, MediaError, MediaKind, MediaPhase, MediaRequest,
    MediaTransferJob, MediaWarning, SidecarEndpoints, SidecarKind, SidecarSettings,
    parse_ytdlp_json,
};
use ruscello_testkit::{FileSpec, Reply, Request, TestServer};
use sha2::{Digest as _, Sha256};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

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

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn make_tar_gz(binary_name: &str, contents: &[u8]) -> TestResult<Vec<u8>> {
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, format!("bin/{binary_name}"), contents)?;
        builder.finish()?;
    }
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(&tar_bytes)?;
    Ok(gz.finish()?)
}

fn make_zip(binary_name: &str, contents: &[u8]) -> TestResult<Vec<u8>> {
    let cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(cursor);
    writer.start_file(
        format!("bin/{binary_name}"),
        zip::write::SimpleFileOptions::default(),
    )?;
    writer.write_all(contents)?;
    let finished = writer.finish()?;
    Ok(finished.into_inner())
}

fn create_mock_ffmpeg(dir: &Path) -> TestResult<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("mock-ffmpeg.sh");
        // Records CLI arguments then concatenates both -i inputs into the last output argument.
        let log_path = dir.join("ffmpeg-args.log");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"-version\" ]; then\n\
               echo \"ffmpeg version 7.1-mock Copyright\"\n\
               exit 0\n\
             fi\n\
             printf '%s\\n' \"$@\" > \"{}\"\n\
             v=\"\"\n\
             a=\"\"\n\
             out=\"\"\n\
             while [ \"$#\" -gt 0 ]; do\n\
               if [ \"$1\" = \"-i\" ]; then\n\
                 shift\n\
                 if [ -z \"$v\" ]; then v=\"$1\"; else a=\"$1\"; fi\n\
               else\n\
                 out=\"$1\"\n\
               fi\n\
               shift\n\
             done\n\
             printf 'MUX:' > \"$out\"\n\
             cat \"$v\" \"$a\" >> \"$out\"\n",
            log_path.display()
        );
        fs::write(&path, script)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }
    #[cfg(windows)]
    {
        let path = dir.join("mock-ffmpeg.cmd");
        let log_path = dir.join("ffmpeg-args.log");
        let script = format!(
            "@echo off\r\n\
             if \"%~1\"==\"-version\" (\r\n\
               echo ffmpeg version 7.1-mock Copyright\r\n\
               exit /b 0\r\n\
             )\r\n\
             echo %* > \"{}\"\r\n\
             set v=\r\n\
             set a=\r\n\
             set out=\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" goto done\r\n\
             if \"%~1\"==\"-i\" (\r\n\
               if \"%v%\"==\"\" (set \"v=%~2\") else (set \"a=%~2\")\r\n\
               shift\r\n\
               shift\r\n\
               goto loop\r\n\
             )\r\n\
             set \"out=%~1\"\r\n\
             shift\r\n\
             goto loop\r\n\
             :done\r\n\
             copy /b /y \"%v%\"+\"%a%\" \"%out%\" >nul\r\n",
            log_path.display()
        );
        fs::write(&path, script)?;
        Ok(path)
    }
}

fn create_mock_ytdlp(
    dir: &Path,
    info_json_path: &Path,
    sub_out_bytes: &[u8],
    cookie_capture: &Path,
) -> TestResult<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("mock-yt-dlp.sh");
        let sub_data_path = dir.join("mock-sub-output.bin");
        fs::write(&sub_data_path, sub_out_bytes)?;
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               echo \"2026.01.01\"\n\
               exit 0\n\
             fi\n\
             is_json=0\n\
             out_tmpl=\"\"\n\
             cookies_file=\"\"\n\
             while [ \"$#\" -gt 0 ]; do\n\
               case \"$1\" in\n\
                 -J) is_json=1 ;;\n\
                 -o) shift; out_tmpl=\"$1\" ;;\n\
                 --cookies) shift; cookies_file=\"$1\" ;;\n\
               esac\n\
               shift\n\
             done\n\
             if [ -n \"$cookies_file\" ] && [ -f \"$cookies_file\" ]; then\n\
               perms=$(stat -c '%a' \"$cookies_file\" 2>/dev/null || stat -f '%Lp' \"$cookies_file\")\n\
               printf 'PERMS=%s\\n' \"$perms\" > \"{}\"\n\
               cat \"$cookies_file\" >> \"{}\"\n\
             fi\n\
             if [ \"$is_json\" -eq 1 ]; then\n\
               cat \"{}\"\n\
               exit 0\n\
             fi\n\
             echo \"RUSCELLO|50|100|100\"\n\
             echo \"RUSCELLO|100|100|100\"\n\
             target=$(printf '%s' \"$out_tmpl\" | sed 's/%(ext)s/mp3/')\n\
             cp \"{}\" \"$target\"\n\
             echo \"$target\"\n",
            cookie_capture.display(),
            cookie_capture.display(),
            info_json_path.display(),
            sub_data_path.display()
        );
        fs::write(&path, script)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }
    #[cfg(windows)]
    {
        let path = dir.join("mock-yt-dlp.cmd");
        let sub_data_path = dir.join("mock-sub-output.bin");
        fs::write(&sub_data_path, sub_out_bytes)?;
        let script = format!(
            "@echo off\r\n\
             if \"%~1\"==\"--version\" (\r\n\
               echo 2026.01.01\r\n\
               exit /b 0\r\n\
             )\r\n\
             setlocal enabledelayedexpansion\r\n\
             set is_json=0\r\n\
             set out_tmpl=\r\n\
             :loop\r\n\
             if \"%~1\"==\"\" goto run\r\n\
             if \"%~1\"==\"-J\" set is_json=1\r\n\
             if \"%~1\"==\"-o\" (\r\n\
               set \"out_tmpl=%~2\"\r\n\
               shift\r\n\
             )\r\n\
             if \"%~1\"==\"--cookies\" (\r\n\
               copy /y \"%~2\" \"{}\" >nul\r\n\
               shift\r\n\
             )\r\n\
             shift\r\n\
             goto loop\r\n\
             :run\r\n\
             if \"%is_json%\"==\"1\" (\r\n\
               type \"{}\"\r\n\
               exit /b 0\r\n\
             )\r\n\
             echo RUSCELLO^|50^|100^|100\r\n\
             echo RUSCELLO^|100^|100^|100\r\n\
             set \"target=!out_tmpl:%%(ext)s=mp3!\"\r\n\
             copy /y \"{}\" \"!target!\" >nul\r\n\
             echo !target!\r\n",
            cookie_capture.display(),
            info_json_path.display(),
            sub_data_path.display()
        );
        fs::write(&path, script)?;
        Ok(path)
    }
}

const TS_PACKET: usize = 188;
const TS_SYNC: u8 = 0x47;

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn crc32_mpeg(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn encode_ts_timestamp(target: &mut [u8; 5], value: u64) {
    let value = value & ((1_u64 << 33) - 1);
    let prefix = target[0] & 0xF0;
    target[0] = prefix | (((value >> 30) as u8 & 0x07) << 1) | 0x01;
    target[1] = (value >> 22) as u8;
    target[2] = (((value >> 15) as u8) & 0x7F) << 1 | 0x01;
    target[3] = (value >> 7) as u8;
    target[4] = ((value as u8) << 1) | 0x01;
}

fn ts_packet(pid: u16, pusi: bool, payload: &[u8], cc: u8) -> Vec<u8> {
    let mut packet = vec![0xFF_u8; TS_PACKET];
    packet[0] = TS_SYNC;
    packet[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F);
    packet[2] = pid as u8;
    let take = payload.len().min(184);
    if take == 184 {
        packet[3] = 0x10 | (cc & 0x0F);
        packet[4..188].copy_from_slice(&payload[..take]);
    } else {
        let af_len = 183 - take;
        packet[3] = 0x30 | (cc & 0x0F);
        packet[4] = af_len as u8;
        if af_len >= 1 {
            packet[5] = 0;
        }
        let start = 5 + af_len;
        packet[start..start + take].copy_from_slice(&payload[..take]);
    }
    packet
}

fn build_pes(stream_id: u8, pts: u64, dts: u64, payload: &[u8]) -> Vec<u8> {
    let mut data = vec![0x00, 0x00, 0x01, stream_id];
    let header_data_len = 10_usize;
    let total = 9 + header_data_len + payload.len();
    data.extend_from_slice(&((total - 6) as u16).to_be_bytes());
    data.push(0x80);
    data.push(0xC0);
    data.push(header_data_len as u8);
    let mut pts_buf = [0x31, 0, 1, 0, 1];
    encode_ts_timestamp(&mut pts_buf, pts);
    data.extend_from_slice(&pts_buf);
    let mut dts_buf = [0x11, 0, 1, 0, 1];
    encode_ts_timestamp(&mut dts_buf, dts);
    data.extend_from_slice(&dts_buf);
    data.extend_from_slice(payload);
    data
}

fn build_ts_track(stream_id: u8, pid: u16, stream_type: u8, frames: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let pmt_pid: u16 = 0x1000;

    let mut pat = vec![
        0x00,
        0xB0,
        13,
        0x00,
        0x01,
        0xC1,
        0x00,
        0x00,
        0x00,
        0x01,
        0xE0 | ((pmt_pid >> 8) as u8 & 0x1F),
        pmt_pid as u8,
    ];
    pat.extend_from_slice(&crc32_mpeg(&pat).to_be_bytes());

    let mut pmt = vec![
        0x02,
        0xB0,
        0,
        0x00,
        0x01,
        0xC1,
        0x00,
        0x00,
        0xE0 | ((pid >> 8) as u8 & 0x1F),
        pid as u8,
        0xF0,
        0x00,
        stream_type,
        0xE0 | ((pid >> 8) as u8 & 0x1F),
        pid as u8,
        0xF0,
        0x00,
    ];
    let section_length = pmt.len() - 3 + 4;
    pmt[1] = 0xB0 | ((section_length >> 8) as u8 & 0x0F);
    pmt[2] = section_length as u8;
    pmt.extend_from_slice(&crc32_mpeg(&pmt).to_be_bytes());

    let mut bytes = Vec::new();
    let mut psi_cc = 0_u8;
    let push = |bytes: &mut Vec<u8>, pid: u16, payload: &[u8], cc: &mut u8| {
        let mut first = true;
        for chunk in payload.chunks(184) {
            bytes.extend_from_slice(&ts_packet(pid, first, chunk, *cc));
            first = false;
            *cc = (*cc + 1) & 0x0F;
        }
    };
    let mut pat_payload = vec![0];
    pat_payload.extend_from_slice(&pat);
    push(&mut bytes, 0, &pat_payload, &mut psi_cc);
    let mut pmt_payload = vec![0];
    pmt_payload.extend_from_slice(&pmt);
    push(&mut bytes, pmt_pid, &pmt_payload, &mut psi_cc);

    let mut stream_cc = 0_u8;
    for (dts, frame) in frames {
        let pes = build_pes(stream_id, *dts, *dts, frame);
        push(&mut bytes, pid, &pes, &mut stream_cc);
    }
    bytes
}

fn ts_media_playlist(segment: &str) -> Vec<u8> {
    format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:3.0,\n{segment}\n#EXT-X-ENDLIST\n"
    )
    .into_bytes()
}

#[tokio::test]
async fn hls_split_audio_native_ts_and_muxed_fallback_without_ffmpeg() -> TestResult {
    let server = TestServer::start().await?;
    let temp = tempfile::tempdir()?;

    // --- Case 1: separate TS audio, native MPEG-TS remux without ffmpeg ---
    let video_ts = build_ts_track(
        0xE0,
        0x100,
        0x1B,
        &[
            (0, b"VIDEO-FRAME-0".to_vec()),
            (3600, b"VIDEO-FRAME-1".to_vec()),
        ],
    );
    let audio_ts = build_ts_track(
        0xC0,
        0x101,
        0x0F,
        &[
            (1800, b"AUDIO-FRAME-0".to_vec()),
            (5400, b"AUDIO-FRAME-1".to_vec()),
        ],
    );
    let v_clone = video_ts.clone();
    server.route("/hls/ts/v720.ts", move |_| {
        Reply::bytes("video/mp2t", v_clone.clone())
    });
    let a_clone = audio_ts.clone();
    server.route("/hls/ts/a.ts", move |_| {
        Reply::bytes("video/mp2t", a_clone.clone())
    });
    let v_pl = ts_media_playlist("/hls/ts/v720.ts");
    server.route("/hls/ts/v720.m3u8", move |_| {
        Reply::bytes("application/vnd.apple.mpegurl", v_pl.clone())
    });
    let a_pl = ts_media_playlist("/hls/ts/a.ts");
    server.route("/hls/ts/a.m3u8", move |_| {
        Reply::bytes("application/vnd.apple.mpegurl", a_pl.clone())
    });
    let ts_master_url = server.route("/hls/ts/master.m3u8", |_| {
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Italian\",DEFAULT=YES,AUTOSELECT=YES,FORCED=NO,LANGUAGE=\"ita\",URI=\"/hls/ts/a.m3u8\"\n\
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English [CC]\",DEFAULT=NO,FORCED=NO,LANGUAGE=\"eng\",URI=\"/hls/ts/subs.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720,AUDIO=\"audio\",SUBTITLES=\"subs\",CODECS=\"avc1.4d401f,mp4a.40.2\"\n\
/hls/ts/v720.m3u8\n";
        Reply::bytes("application/vnd.apple.mpegurl", master.as_bytes().to_vec())
    });

    let http = HttpDownloader::new()?;
    let engine = MediaEngine::new(http, temp.path(), SidecarEndpoints::default())?;
    let cancel = CancellationToken::new();
    let headers = HeaderMap::new();
    let bw = BandwidthContext::default();
    let no_ffmpeg = SidecarSettings::default();

    let ts_url = Url::parse(&ts_master_url)?;
    let ts_inspection = engine
        .inspect(&ts_url, &headers, &no_ffmpeg, &cancel)
        .await?;
    assert!(!ts_inspection.ffmpeg_available);
    assert_eq!(ts_inspection.formats[0].id, "best");
    assert_eq!(ts_inspection.formats[0].ext, "ts");
    let v720 = ts_inspection
        .formats
        .iter()
        .find(|format| format.height == Some(720))
        .ok_or("missing 720p format")?;
    assert_eq!(v720.ext, "ts");
    assert!(v720.has_audio && v720.needs_merge);
    assert!(
        ts_inspection
            .formats
            .iter()
            .any(|format| format.id == "audio" && format.ext == "ts")
    );
    assert!(ts_inspection.formats.iter().all(|format| format.has_audio));

    let warnings = Arc::new(Mutex::new(Vec::new()));
    let warn_ref = warnings.clone();
    let on_warning = move |warning| {
        if let Ok(mut guard) = warn_ref.lock() {
            guard.push(warning);
        }
    };
    let native_out = engine
        .download(MediaTransferJob {
            url: &ts_url,
            request: &MediaRequest {
                kind: MediaKind::Hls,
                format_selector: Some("720p".to_owned()),
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("hls-ts-work"),
            ready_dir: &temp.path().join("hls-ts-ready"),
            filename_hint: Some("Native TS"),
            concurrency: 1,
            bandwidth: &bw,
            settings: &no_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &on_warning,
        })
        .await?;
    assert_eq!(
        native_out.extension().and_then(|ext| ext.to_str()),
        Some("ts")
    );
    assert!(
        warnings
            .lock()
            .map_err(|error| format!("{error}"))?
            .contains(&MediaWarning::FfmpegMissingNativeMerge)
    );
    let merged = fs::read(&native_out)?;
    assert_eq!(merged.len() % TS_PACKET, 0);
    assert!(merged.chunks(TS_PACKET).all(|packet| packet[0] == TS_SYNC));
    assert!(contains_bytes(&merged, b"VIDEO-FRAME-0"));
    assert!(contains_bytes(&merged, b"VIDEO-FRAME-1"));
    assert!(contains_bytes(&merged, b"AUDIO-FRAME-0"));
    assert!(contains_bytes(&merged, b"AUDIO-FRAME-1"));

    // --- Case 2: mixed fMP4 split + muxed variant; fallback and ffmpeg paths ---
    let mp4_playlist = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n\
#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"/hls/mixed/v-init.mp4\"\n\
#EXTINF:3.0,\n/hls/mixed/v.m4s\n#EXT-X-ENDLIST\n";
    let mp4_audio_playlist = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n\
#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"/hls/mixed/a-init.mp4\"\n\
#EXTINF:3.0,\n/hls/mixed/a.m4s\n#EXT-X-ENDLIST\n";
    server.route("/hls/mixed/v1080.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            mp4_playlist.as_bytes().to_vec(),
        )
    });
    server.route("/hls/mixed/a.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            mp4_audio_playlist.as_bytes().to_vec(),
        )
    });
    server.route("/hls/mixed/v-init.mp4", |_| {
        Reply::bytes("video/mp4", b"VINIT".to_vec())
    });
    server.route("/hls/mixed/v.m4s", |_| {
        Reply::bytes("video/mp4", b"VSEG".to_vec())
    });
    server.route("/hls/mixed/a-init.mp4", |_| {
        Reply::bytes("audio/mp4", b"AINIT".to_vec())
    });
    server.route("/hls/mixed/a.m4s", |_| {
        Reply::bytes("audio/mp4", b"ASEG".to_vec())
    });

    let muxed_pl = ts_media_playlist("/hls/mixed/muxed.ts");
    server.route("/hls/mixed/muxed.m3u8", move |_| {
        Reply::bytes("application/vnd.apple.mpegurl", muxed_pl.clone())
    });
    server.route("/hls/mixed/muxed.ts", |_| {
        Reply::bytes("video/mp2t", b"MUXED-STREAM".to_vec())
    });
    let mixed_master_url = server.route("/hls/mixed/master.m3u8", |_| {
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",DEFAULT=YES,URI=\"/hls/mixed/a.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO=\"audio\",CODECS=\"avc1.640028,mp4a.40.2\"\n\
/hls/mixed/v1080.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=2200000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"\n\
/hls/mixed/muxed.m3u8\n";
        Reply::bytes("application/vnd.apple.mpegurl", master.as_bytes().to_vec())
    });

    let mixed_url = Url::parse(&mixed_master_url)?;
    let mixed_inspection = engine
        .inspect(&mixed_url, &headers, &no_ffmpeg, &cancel)
        .await?;
    assert_eq!(mixed_inspection.formats[0].id, "best");
    assert_eq!(mixed_inspection.formats[0].height, Some(720));
    assert!(!mixed_inspection.formats[0].needs_merge);
    assert!(
        mixed_inspection
            .formats
            .iter()
            .all(|format| !format.id.ends_with("v1080.m3u8"))
    );
    let mixed_audio = mixed_inspection
        .formats
        .iter()
        .find(|format| format.id == "audio")
        .ok_or("missing mixed audio format")?;
    assert_eq!(mixed_audio.ext, "m4a");

    let fallback_warnings = Arc::new(Mutex::new(Vec::new()));
    let fallback_ref = fallback_warnings.clone();
    let on_fallback_warning = move |warning| {
        if let Ok(mut guard) = fallback_ref.lock() {
            guard.push(warning);
        }
    };
    let fallback_out = engine
        .download(MediaTransferJob {
            url: &mixed_url,
            request: &MediaRequest {
                kind: MediaKind::Hls,
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("hls-mixed-work"),
            ready_dir: &temp.path().join("hls-mixed-ready"),
            filename_hint: Some("Mixed Stream"),
            concurrency: 1,
            bandwidth: &bw,
            settings: &no_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &on_fallback_warning,
        })
        .await?;
    assert_eq!(
        fallback_out.extension().and_then(|ext| ext.to_str()),
        Some("ts")
    );
    assert_eq!(fs::read(&fallback_out)?, b"MUXED-STREAM");
    {
        let recorded = fallback_warnings
            .lock()
            .map_err(|error| format!("{error}"))?;
        assert_eq!(
            recorded.as_slice(),
            &[MediaWarning::FfmpegMissingMuxedFallback]
        );
    }

    // With ffmpeg available, the fMP4 split variant is muxed to `.mp4` without warnings.
    let mock_ff = create_mock_ffmpeg(temp.path())?;
    let with_ffmpeg = SidecarSettings {
        ffmpeg_consent: true,
        ffmpeg_custom_path: Some(mock_ff),
        ..SidecarSettings::default()
    };
    let ff_inspection = engine
        .inspect(&mixed_url, &headers, &with_ffmpeg, &cancel)
        .await?;
    assert!(ff_inspection.ffmpeg_available);
    assert_eq!(ff_inspection.formats[0].height, Some(1080));
    assert_eq!(ff_inspection.formats[0].ext, "mp4");
    assert!(ff_inspection.formats[0].needs_merge && ff_inspection.formats[0].has_audio);
    let ff_warnings = Arc::new(Mutex::new(Vec::new()));
    let ff_ref = ff_warnings.clone();
    let on_ff_warning = move |warning| {
        if let Ok(mut guard) = ff_ref.lock() {
            guard.push(warning);
        }
    };
    let ff_out = engine
        .download(MediaTransferJob {
            url: &mixed_url,
            request: &MediaRequest {
                kind: MediaKind::Hls,
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("hls-ff-work"),
            ready_dir: &temp.path().join("hls-ff-ready"),
            filename_hint: Some("FFmpeg Stream"),
            concurrency: 1,
            bandwidth: &bw,
            settings: &with_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &on_ff_warning,
        })
        .await?;
    assert_eq!(ff_out.extension().and_then(|ext| ext.to_str()), Some("mp4"));
    let ff_bytes = fs::read(&ff_out)?;
    assert!(contains_bytes(&ff_bytes, b"VINIT"));
    assert!(contains_bytes(&ff_bytes, b"AINIT"));
    assert!(
        ff_warnings
            .lock()
            .map_err(|error| format!("{error}"))?
            .is_empty()
    );

    // --- Case 3: split fMP4 without ffmpeg and no muxed variant -> FfmpegRequired ---
    let split_only_url = server.route("/hls/split/master.m3u8", |_| {
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",DEFAULT=YES,URI=\"/hls/mixed/a.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO=\"audio\",CODECS=\"avc1.640028,mp4a.40.2\"\n\
/hls/mixed/v1080.m3u8\n";
        Reply::bytes("application/vnd.apple.mpegurl", master.as_bytes().to_vec())
    });
    let split_url = Url::parse(&split_only_url)?;
    let inspect_err = engine
        .inspect(&split_url, &headers, &no_ffmpeg, &cancel)
        .await
        .err()
        .ok_or("expected inspect to require ffmpeg")?;
    assert!(matches!(inspect_err, MediaError::FfmpegRequired));
    let split_ready = temp.path().join("hls-split-ready");
    let download_err = engine
        .download(MediaTransferJob {
            url: &split_url,
            request: &MediaRequest {
                kind: MediaKind::Hls,
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("hls-split-work"),
            ready_dir: &split_ready,
            filename_hint: Some("Split Stream"),
            concurrency: 1,
            bandwidth: &bw,
            settings: &no_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &|_| {},
        })
        .await
        .err()
        .ok_or("expected download to require ffmpeg")?;
    assert!(matches!(download_err, MediaError::FfmpegRequired));
    assert!(!split_ready.exists());

    // --- Case 4: native TS attempt fails on non-TS bytes -> late muxed fallback ---
    server.route("/hls/late/v1080.m3u8", |_| {
        let playlist = ts_media_playlist("/hls/late/v1080.ts");
        Reply::bytes("application/vnd.apple.mpegurl", playlist)
    });
    server.route("/hls/late/a.m3u8", |_| {
        let playlist = ts_media_playlist("/hls/late/a.ts");
        Reply::bytes("application/vnd.apple.mpegurl", playlist)
    });
    server.route("/hls/late/v1080.ts", |_| {
        Reply::bytes("video/mp2t", b"NOT-A-TS-VIDEO".to_vec())
    });
    server.route("/hls/late/a.ts", |_| {
        Reply::bytes("video/mp2t", b"NOT-A-TS-AUDIO".to_vec())
    });
    server.route("/hls/late/muxed.m3u8", |_| {
        let playlist = ts_media_playlist("/hls/late/muxed.ts");
        Reply::bytes("application/vnd.apple.mpegurl", playlist)
    });
    server.route("/hls/late/muxed.ts", |_| {
        Reply::bytes("video/mp2t", b"MUXED-LATE".to_vec())
    });
    let late_master_url = server.route("/hls/late/master.m3u8", |_| {
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"English\",DEFAULT=YES,URI=\"/hls/late/a.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,AUDIO=\"audio\",CODECS=\"avc1.640028,mp4a.40.2\"\n\
/hls/late/v1080.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=2200000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"\n\
/hls/late/muxed.m3u8\n";
        Reply::bytes("application/vnd.apple.mpegurl", master.as_bytes().to_vec())
    });
    let late_url = Url::parse(&late_master_url)?;
    let late_warnings = Arc::new(Mutex::new(Vec::new()));
    let late_ref = late_warnings.clone();
    let on_late_warning = move |warning| {
        if let Ok(mut guard) = late_ref.lock() {
            guard.push(warning);
        }
    };
    let late_out = engine
        .download(MediaTransferJob {
            url: &late_url,
            request: &MediaRequest {
                kind: MediaKind::Hls,
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("hls-late-work"),
            ready_dir: &temp.path().join("hls-late-ready"),
            filename_hint: Some("Late Fallback"),
            concurrency: 1,
            bandwidth: &bw,
            settings: &no_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &on_late_warning,
        })
        .await?;
    assert_eq!(fs::read(&late_out)?, b"MUXED-LATE");
    assert_eq!(
        late_warnings
            .lock()
            .map_err(|error| format!("{error}"))?
            .as_slice(),
        &[MediaWarning::FfmpegMissingMuxedFallback]
    );
    Ok(())
}

#[tokio::test]
async fn hls_master_quality_selection_aes128_decryption_and_segment_resume() -> TestResult {
    let server = TestServer::start().await?;
    let temp = tempfile::tempdir()?;

    let key: [u8; 16] = *b"ruscello-aes-key";
    let iv: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

    let plain_segments: Vec<Vec<u8>> = (0..4)
        .map(|i| format!("TS-PKT-{i}-{}", "X".repeat(256)).into_bytes())
        .collect();
    let enc_segments: Vec<Vec<u8>> = plain_segments
        .iter()
        .map(|plain| encrypt_aes128(&key, &iv, plain))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("aes setup failed: {e}"))?;

    let observed_cookie = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let cookie_ref = observed_cookie.clone();
    let key_hits = Arc::new(AtomicUsize::new(0));
    let key_hits_ref = key_hits.clone();
    server.route("/hls/key.bin", move |req: Request| {
        key_hits_ref.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = cookie_ref.lock() {
            guard.push(
                req.headers
                    .get("cookie")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned),
            );
        }
        Reply::bytes("application/octet-stream", key.to_vec())
    });

    let fail_seg2_once = Arc::new(AtomicBool::new(true));
    let seg_hits: Vec<Arc<AtomicUsize>> = (0..4).map(|_| Arc::new(AtomicUsize::new(0))).collect();

    for (idx, cipher) in enc_segments.into_iter().enumerate() {
        let hit_counter = seg_hits[idx].clone();
        let fail_flag = fail_seg2_once.clone();
        server.route(&format!("/hls/720/{idx}.ts"), move |_| {
            if idx == 2 && fail_flag.swap(false, Ordering::AcqRel) {
                return Reply::status(StatusCode::FORBIDDEN);
            }
            hit_counter.fetch_add(1, Ordering::Relaxed);
            Reply::bytes("video/mp2t", cipher.clone())
        });
    }

    let med_playlist = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-KEY:METHOD=AES-128,URI=\"/hls/key.bin\",IV=0x000102030405060708090a0b0c0d0e0f
#EXTINF:5.0,
/hls/720/0.ts
#EXTINF:5.0,
/hls/720/1.ts
#EXTINF:5.0,
/hls/720/2.ts
#EXTINF:5.0,
/hls/720/3.ts
#EXT-X-ENDLIST
";
    let high_playlist = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:5.0,
/hls/1080/0.ts
#EXT-X-ENDLIST
";
    server.route("/hls/720.m3u8", move |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            med_playlist.as_bytes().to_vec(),
        )
    });
    server.route("/hls/1080.m3u8", move |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            high_playlist.as_bytes().to_vec(),
        )
    });
    let master_url = server.route("/hls/master.m3u8", |_| {
        let master = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\"
/hls/1080.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2200000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"
/hls/720.m3u8
";
        Reply::bytes("application/vnd.apple.mpegurl", master.as_bytes().to_vec())
    });

    let master = Url::parse(&master_url)?;
    let http = HttpDownloader::new()?;
    let engine = MediaEngine::new(http, temp.path(), SidecarEndpoints::default())?;

    let mut headers = HeaderMap::new();
    headers.insert(COOKIE, HeaderValue::from_static("session=secret123"));
    let settings = SidecarSettings::default();
    let cancel = CancellationToken::new();

    let inspection = engine
        .inspect(&master, &headers, &settings, &cancel)
        .await?;
    assert_eq!(inspection.kind, MediaKind::Hls);
    assert!(inspection.formats.iter().any(|f| f.height == Some(1080)));
    assert!(inspection.formats.iter().any(|f| f.height == Some(720)));

    let working = temp.path().join("work");
    let ready = temp.path().join("ready");
    let bw = BandwidthContext::default();
    let (prog_tx, _prog_rx) = watch::channel(DownloadProgress::default());

    let request = MediaRequest {
        kind: MediaKind::Hls,
        format_selector: Some("720p".to_owned()),
        title: Some("Demo Stream".to_owned()),
        ..MediaRequest::default()
    };

    // First run fails at segment 2 with 403 while concurrency = 1 keeps segments 0 and 1 committed.
    let err = engine
        .download(MediaTransferJob {
            url: &master,
            request: &request,
            session_headers: &headers,
            working_dir: &working,
            ready_dir: &ready,
            filename_hint: Some("Demo Stream"),
            concurrency: 1,
            bandwidth: &bw,
            settings: &settings,
            cancellation: &cancel,
            progress: Some(&prog_tx),
            on_phase: &|_| {},
            on_warning: &|_| {},
        })
        .await
        .err()
        .ok_or("expected first run to fail at segment 2")?;
    assert!(matches!(err, MediaError::HttpStatus(403)));
    assert!(working.join("hls/video/segments.ctl").is_file());
    assert_eq!(seg_hits[0].load(Ordering::Relaxed), 1);
    assert_eq!(seg_hits[1].load(Ordering::Relaxed), 1);
    assert_eq!(seg_hits[2].load(Ordering::Relaxed), 0);

    // Resume on same working_dir: completed segments 0 and 1 MUST NOT be re-downloaded.
    let output_path = engine
        .download(MediaTransferJob {
            url: &master,
            request: &request,
            session_headers: &headers,
            working_dir: &working,
            ready_dir: &ready,
            filename_hint: Some("Demo Stream"),
            concurrency: 2,
            bandwidth: &bw,
            settings: &settings,
            cancellation: &cancel,
            progress: Some(&prog_tx),
            on_phase: &|_| {},
            on_warning: &|_| {},
        })
        .await?;

    assert_eq!(seg_hits[0].load(Ordering::Relaxed), 1);
    assert_eq!(seg_hits[1].load(Ordering::Relaxed), 1);
    assert_eq!(seg_hits[2].load(Ordering::Relaxed), 1);
    assert_eq!(seg_hits[3].load(Ordering::Relaxed), 1);
    assert!(!working.join("hls/video/segments.ctl").exists());
    assert!(key_hits.load(Ordering::Relaxed) >= 1);

    let expected_plain: Vec<u8> = plain_segments.concat();
    let actual_plain = fs::read(&output_path)?;
    assert_eq!(actual_plain, expected_plain);

    let cookies = observed_cookie.lock().map_err(|e| format!("{e}"))?;
    assert!(
        cookies
            .iter()
            .any(|c| c.as_deref() == Some("session=secret123"))
    );
    Ok(())
}

#[tokio::test]
async fn dash_mpd_segment_template_segment_list_native_ts_and_ffmpeg_mux() -> TestResult {
    let server = TestServer::start().await?;
    let temp = tempfile::tempdir()?;

    let init_v = b"INIT_V|";
    let seg_v1 = b"VSEG1|";
    let seg_v2 = b"VSEG2|";
    let init_a = b"INIT_A|";
    let seg_a1 = b"ASEG1|";
    let seg_a2 = b"ASEG2";

    server.route("/dash/v720/init.mp4", move |_| {
        Reply::bytes("video/mp4", init_v.to_vec())
    });
    server.route("/dash/v720/1.m4s", move |_| {
        Reply::bytes("video/mp4", seg_v1.to_vec())
    });
    server.route("/dash/v720/2.m4s", move |_| {
        Reply::bytes("video/mp4", seg_v2.to_vec())
    });
    server.route("/dash/a/init.mp4", move |_| {
        Reply::bytes("audio/mp4", init_a.to_vec())
    });
    server.route("/dash/a/1.m4s", move |_| {
        Reply::bytes("audio/mp4", seg_a1.to_vec())
    });
    server.route("/dash/a/2.m4s", move |_| {
        Reply::bytes("audio/mp4", seg_a2.to_vec())
    });

    let timeline_mpd_url = server.route("/dash/timeline.mpd", |_| {
        let mpd = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD type="static" mediaPresentationDuration="PT4.0S">
  <Period>
    <AdaptationSet mimeType="video/mp4" contentType="video">
      <SegmentTemplate initialization="/dash/$RepresentationID$/init.mp4" media="/dash/$RepresentationID$/$Number$.m4s" startNumber="1" timescale="1000">
        <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v720" bandwidth="2000000" width="1280" height="720" codecs="avc1.4d401f"/>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" contentType="audio" lang="en">
      <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2">
        <SegmentTemplate initialization="/dash/a/init.mp4" media="/dash/a/$Number$.m4s" startNumber="1" timescale="1000">
          <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        Reply::bytes("application/dash+xml", mpd.as_bytes().to_vec())
    });

    let list_mpd_url = server.route("/dash/list.mpd", |_| {
        let mpd = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD type="static" mediaPresentationDuration="PT4.0S">
  <Period>
    <AdaptationSet mimeType="video/mp4" contentType="video">
      <Representation id="v720" bandwidth="2000000" width="1280" height="720">
        <SegmentList>
          <Initialization sourceURL="/dash/v720/init.mp4"/>
          <SegmentURL media="/dash/v720/1.m4s"/>
          <SegmentURL media="/dash/v720/2.m4s"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        Reply::bytes("application/dash+xml", mpd.as_bytes().to_vec())
    });

    let http = HttpDownloader::new()?;
    let engine = MediaEngine::new(http, temp.path(), SidecarEndpoints::default())?;
    let cancel = CancellationToken::new();
    let headers = HeaderMap::new();
    let bw = BandwidthContext::default();

    // 1) Separate fMP4 tracks without ffmpeg must fail clearly, never write video-only output.
    let timeline_url = Url::parse(&timeline_mpd_url)?;
    let no_ffmpeg = SidecarSettings::default();
    let inspect_err = engine
        .inspect(&timeline_url, &headers, &no_ffmpeg, &cancel)
        .await
        .err()
        .ok_or("expected DASH inspect to require ffmpeg")?;
    assert!(matches!(inspect_err, MediaError::FfmpegRequired));

    let ready_no_ff = temp.path().join("dash-ready-1");
    let download_err = engine
        .download(MediaTransferJob {
            url: &timeline_url,
            request: &MediaRequest {
                kind: MediaKind::Dash,
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("dash-work-1"),
            ready_dir: &ready_no_ff,
            filename_hint: Some("Dash Video"),
            concurrency: 2,
            bandwidth: &bw,
            settings: &no_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &|_| {},
        })
        .await
        .err()
        .ok_or("expected DASH download to require ffmpeg")?;
    assert!(matches!(download_err, MediaError::FfmpegRequired));
    assert!(
        !ready_no_ff.exists()
            || fs::read_dir(&ready_no_ff)
                .map_err(|error| format!("{error}"))?
                .next()
                .is_none()
    );

    // 2) With mock ffmpeg: downloads video + audio, transitions to PostProcessing, muxes via -c copy.
    let mock_ff = create_mock_ffmpeg(temp.path())?;
    let with_ffmpeg = SidecarSettings {
        ffmpeg_consent: true,
        ffmpeg_custom_path: Some(mock_ff),
        ..SidecarSettings::default()
    };
    let inspected_ff = engine
        .inspect(&timeline_url, &headers, &with_ffmpeg, &cancel)
        .await?;
    assert!(inspected_ff.ffmpeg_available);
    let best_ff = inspected_ff
        .formats
        .iter()
        .find(|format| format.id == "best")
        .ok_or("missing best format")?;
    assert_eq!(best_ff.ext, "mp4");
    assert!(best_ff.needs_merge && best_ff.has_audio);
    assert!(
        inspected_ff
            .formats
            .iter()
            .filter(|format| format.has_video)
            .all(|format| format.needs_merge && format.has_audio)
    );

    let post_proc_seen = Arc::new(AtomicBool::new(false));
    let post_flag = post_proc_seen.clone();
    let out_muxed = engine
        .download(MediaTransferJob {
            url: &timeline_url,
            request: &MediaRequest {
                kind: MediaKind::Dash,
                format_selector: Some("720p".to_owned()),
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("dash-work-2"),
            ready_dir: &temp.path().join("dash-ready-2"),
            filename_hint: Some("Dash Muxed"),
            concurrency: 2,
            bandwidth: &bw,
            settings: &with_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &move |phase| {
                if phase == MediaPhase::PostProcessing {
                    post_flag.store(true, Ordering::Release);
                }
            },
            on_warning: &|_| {},
        })
        .await?;

    assert!(post_proc_seen.load(Ordering::Acquire));
    assert_eq!(
        out_muxed.extension().and_then(|ext| ext.to_str()),
        Some("mp4")
    );
    let muxed_bytes = fs::read(&out_muxed)?;
    let expected_tail = b"INIT_V|VSEG1|VSEG2|INIT_A|ASEG1|ASEG2";
    assert!(muxed_bytes.ends_with(expected_tail));
    let ff_args = fs::read_to_string(temp.path().join("ffmpeg-args.log"))?;
    assert!(ff_args.contains("-c\ncopy\n") || ff_args.contains("-c copy"));

    // 3) SegmentList support without a separate audio adaptation (muxed representation).
    let list_url = Url::parse(&list_mpd_url)?;
    let inspected_list = engine
        .inspect(&list_url, &headers, &no_ffmpeg, &cancel)
        .await?;
    assert!(
        inspected_list
            .formats
            .iter()
            .filter(|format| format.has_video)
            .all(|format| !format.needs_merge && format.has_audio)
    );
    let out_list = engine
        .download(MediaTransferJob {
            url: &list_url,
            request: &MediaRequest {
                kind: MediaKind::Dash,
                format_selector: Some("best".to_owned()),
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("dash-list-work"),
            ready_dir: &temp.path().join("dash-list-ready"),
            filename_hint: Some("Dash List"),
            concurrency: 2,
            bandwidth: &bw,
            settings: &no_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &|_| {},
        })
        .await?;
    assert_eq!(fs::read(&out_list)?, b"INIT_V|VSEG1|VSEG2|");

    // 4) Separate MPEG-TS tracks without ffmpeg: native remux into `.ts` with warning.
    let video_ts = build_ts_track(
        0xE0,
        0x100,
        0x1B,
        &[
            (0, b"VIDEO-FRAME-0".to_vec()),
            (3600, b"VIDEO-FRAME-1".to_vec()),
        ],
    );
    let audio_ts = build_ts_track(
        0xC0,
        0x101,
        0x0F,
        &[
            (1800, b"AUDIO-FRAME-0".to_vec()),
            (5400, b"AUDIO-FRAME-1".to_vec()),
        ],
    );
    let v_ts = video_ts.clone();
    server.route("/dash-ts/v.ts", move |_| {
        Reply::bytes("video/mp2t", v_ts.clone())
    });
    let a_ts = audio_ts.clone();
    server.route("/dash-ts/a.ts", move |_| {
        Reply::bytes("video/mp2t", a_ts.clone())
    });
    let ts_mpd_url = server.route("/dash-ts/manifest.mpd", |_| {
        let mpd = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD type="static" mediaPresentationDuration="PT4.0S">
  <Period>
    <AdaptationSet mimeType="video/mp2t" contentType="video">
      <Representation id="v720" bandwidth="2000000" width="1280" height="720">
        <SegmentList><SegmentURL media="/dash-ts/v.ts"/></SegmentList>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp2t" contentType="audio" lang="en">
      <Representation id="a1" bandwidth="128000">
        <SegmentList><SegmentURL media="/dash-ts/a.ts"/></SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        Reply::bytes("application/dash+xml", mpd.as_bytes().to_vec())
    });
    let ts_url = Url::parse(&ts_mpd_url)?;
    let ts_inspection = engine
        .inspect(&ts_url, &headers, &no_ffmpeg, &cancel)
        .await?;
    assert!(!ts_inspection.ffmpeg_available);
    let best_ts = ts_inspection
        .formats
        .iter()
        .find(|format| format.id == "best")
        .ok_or("missing TS best format")?;
    assert_eq!(best_ts.ext, "ts");
    assert!(best_ts.needs_merge && best_ts.has_audio);
    let v720_ts = ts_inspection
        .formats
        .iter()
        .find(|format| format.id == "v720")
        .ok_or("missing TS v720 format")?;
    assert_eq!(v720_ts.ext, "ts");

    let warnings = Arc::new(Mutex::new(Vec::new()));
    let warn_ref = warnings.clone();
    let on_warning = move |warning| {
        if let Ok(mut guard) = warn_ref.lock() {
            guard.push(warning);
        }
    };
    let out_ts = engine
        .download(MediaTransferJob {
            url: &ts_url,
            request: &MediaRequest {
                kind: MediaKind::Dash,
                format_selector: Some("720p".to_owned()),
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("dash-ts-work"),
            ready_dir: &temp.path().join("dash-ts-ready"),
            filename_hint: Some("Dash Native TS"),
            concurrency: 2,
            bandwidth: &bw,
            settings: &no_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &on_warning,
        })
        .await?;
    assert_eq!(out_ts.extension().and_then(|ext| ext.to_str()), Some("ts"));
    assert!(
        warnings
            .lock()
            .map_err(|error| format!("{error}"))?
            .contains(&MediaWarning::FfmpegMissingNativeMerge)
    );
    let remuxed = fs::read(&out_ts)?;
    assert_eq!(remuxed.len() % TS_PACKET, 0);
    assert!(remuxed.chunks(TS_PACKET).all(|packet| packet[0] == TS_SYNC));
    assert!(contains_bytes(&remuxed, b"VIDEO-FRAME-0"));
    assert!(contains_bytes(&remuxed, b"AUDIO-FRAME-0"));

    // 5) Native remux failure on split tracks without muxed fallback -> FfmpegRequired.
    server.route("/dash-bad/v.ts", |_| {
        Reply::bytes("video/mp2t", b"NOT-TS-VIDEO".to_vec())
    });
    server.route("/dash-bad/a.ts", |_| {
        Reply::bytes("audio/mp2t", b"NOT-TS-AUDIO".to_vec())
    });
    let bad_mpd_url = server.route("/dash-bad/manifest.mpd", |_| {
        let mpd = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD type="static" mediaPresentationDuration="PT4.0S">
  <Period>
    <AdaptationSet mimeType="video/mp2t" contentType="video">
      <Representation id="v720" bandwidth="2000000" width="1280" height="720">
        <SegmentList><SegmentURL media="/dash-bad/v.ts"/></SegmentList>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp2t" contentType="audio">
      <Representation id="a1" bandwidth="128000">
        <SegmentList><SegmentURL media="/dash-bad/a.ts"/></SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        Reply::bytes("application/dash+xml", mpd.as_bytes().to_vec())
    });
    let bad_url = Url::parse(&bad_mpd_url)?;
    let bad_ready = temp.path().join("dash-bad-ready");
    let bad_err = engine
        .download(MediaTransferJob {
            url: &bad_url,
            request: &MediaRequest {
                kind: MediaKind::Dash,
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("dash-bad-work"),
            ready_dir: &bad_ready,
            filename_hint: Some("Dash Bad TS"),
            concurrency: 2,
            bandwidth: &bw,
            settings: &no_ffmpeg,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &|_| {},
        })
        .await
        .err()
        .ok_or("expected bad native TS remux to fail")?;
    assert!(matches!(bad_err, MediaError::FfmpegRequired));
    assert!(
        !bad_ready.exists()
            || fs::read_dir(&bad_ready)
                .map_err(|error| format!("{error}"))?
                .next()
                .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn sidecar_manager_consent_sha256_verification_custom_path_and_auto_update() -> TestResult {
    let server = TestServer::start().await?;
    let temp = tempfile::tempdir()?;

    let ytdlp_v1 = b"#!/bin/sh\necho 2026.01.01\n";
    let ytdlp_v2 = b"#!/bin/sh\necho 2026.02.01\n";
    let current_tag = Arc::new(Mutex::new("2026.01.01".to_owned()));
    let return_bad_sha = Arc::new(AtomicBool::new(true));

    let yt_v1_url = server.route("/dl/yt-dlp-v1", move |_| {
        Reply::bytes("application/octet-stream", ytdlp_v1.to_vec())
    });
    let yt_v2_url = server.route("/dl/yt-dlp-v2", move |_| {
        Reply::bytes("application/octet-stream", ytdlp_v2.to_vec())
    });

    let bad_sha_flag = return_bad_sha.clone();
    let tag_for_sums = current_tag.clone();
    let sha_v1 = sha256_hex(ytdlp_v1);
    let sha_v2 = sha256_hex(ytdlp_v2);
    let ytdlp_sums_url = server.route("/dl/SHA2-256SUMS", move |_| {
        if bad_sha_flag.load(Ordering::Acquire) {
            let zero = "0".repeat(64);
            return Reply::bytes(
                "text/plain",
                format!("{zero}  yt-dlp\n{zero}  yt-dlp_linux\n{zero}  yt-dlp_linux_aarch64\n{zero}  yt-dlp.exe\n{zero}  yt-dlp_macos\n")
                    .into_bytes(),
            );
        }
        let is_v2 = tag_for_sums.lock().is_ok_and(|g| *g == "2026.02.01");
        let digest = if is_v2 { &sha_v2 } else { &sha_v1 };
        Reply::bytes(
            "text/plain",
            format!("{digest}  yt-dlp\n{digest}  yt-dlp_linux\n{digest}  yt-dlp_linux_aarch64\n{digest}  yt-dlp.exe\n{digest}  yt-dlp_macos\n")
                .into_bytes(),
        )
    });

    let tag_for_release = current_tag.clone();
    let ytdlp_rel_url = server.route("/releases/yt-dlp/latest", move |_| {
        let tag = tag_for_release
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "2026.01.01".to_owned());
        let dl_url = if tag == "2026.02.01" {
            &yt_v2_url
        } else {
            &yt_v1_url
        };
        let body = serde_json::json!({
            "tag_name": tag,
            "assets": [
                { "name": "yt-dlp_linux", "browser_download_url": dl_url },
                { "name": "yt-dlp_linux_aarch64", "browser_download_url": dl_url },
                { "name": "yt-dlp_macos", "browser_download_url": dl_url },
                { "name": "yt-dlp.exe", "browser_download_url": dl_url },
                { "name": "SHA2-256SUMS", "browser_download_url": ytdlp_sums_url }
            ]
        });
        Reply::bytes("application/json", body.to_string().into_bytes())
    });

    // Archive extraction + SHA-256 verification test for ffmpeg (tar.gz on Unix, zip on Windows).
    let ff_bin_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let ff_payload = b"mock-ffmpeg-binary-payload";
    let (ff_asset_name, ff_archive) = if cfg!(windows) {
        (
            "ffmpeg-n7.1-latest-win64-gpl-7.1.zip",
            make_zip(ff_bin_name, ff_payload)?,
        )
    } else if cfg!(target_os = "macos") {
        ("ffmpeg", ff_payload.to_vec())
    } else if cfg!(target_arch = "aarch64") {
        (
            "ffmpeg-n7.1-linuxarm64-mock.tar.gz",
            make_tar_gz(ff_bin_name, ff_payload)?,
        )
    } else {
        (
            "ffmpeg-n7.1-linux64-mock.tar.gz",
            make_tar_gz(ff_bin_name, ff_payload)?,
        )
    };
    let ff_digest = sha256_hex(&ff_archive);
    let ff_dl_url = server.route("/dl/ffmpeg-archive", move |_| {
        Reply::bytes("application/octet-stream", ff_archive.clone())
    });
    let ff_sha_url = server.route("/dl/ffmpeg-sha256", move |_| {
        Reply::bytes("text/plain", ff_digest.as_bytes().to_vec())
    });
    let ff_rel_url = server.route("/releases/ffmpeg/latest", move |_| {
        let body = serde_json::json!({
            "tag_name": "n7.1-mock",
            "assets": [
                { "name": ff_asset_name, "browser_download_url": ff_dl_url },
                { "name": format!("{ff_asset_name}.sha256"), "browser_download_url": ff_sha_url }
            ]
        });
        Reply::bytes("application/json", body.to_string().into_bytes())
    });

    let endpoints = SidecarEndpoints {
        ytdlp_release_url: ytdlp_rel_url,
        ffmpeg_release_url: ff_rel_url,
        auto_update_interval_secs: 0,
    };
    let engine = MediaEngine::new(HttpDownloader::new()?, temp.path(), endpoints)?;
    let cancel = CancellationToken::new();

    // Consent gate must refuse downloads until user explicitly opts in.
    let err = engine
        .install_sidecar(SidecarKind::YtDlp, &SidecarSettings::default(), &cancel)
        .await
        .err()
        .ok_or("expected ConsentRequired error")?;
    assert!(matches!(
        err,
        MediaError::ConsentRequired(SidecarKind::YtDlp)
    ));

    // Mismatched SHA-256 must fail loudly before replacing binary.
    let mut settings = SidecarSettings {
        ytdlp_consent: true,
        ytdlp_auto_update: true,
        ffmpeg_consent: true,
        ..SidecarSettings::default()
    };
    let mismatch = engine
        .install_sidecar(SidecarKind::YtDlp, &settings, &cancel)
        .await
        .err()
        .ok_or("expected ChecksumMismatch error")?;
    assert!(matches!(mismatch, MediaError::ChecksumMismatch { .. }));

    // Verified yt-dlp installation succeeds.
    return_bad_sha.store(false, Ordering::Release);
    let status_yt = engine
        .install_sidecar(SidecarKind::YtDlp, &settings, &cancel)
        .await?;
    assert!(status_yt.installed);
    assert!(status_yt.managed);
    assert_eq!(status_yt.version.as_deref(), Some("2026.01.01"));

    // Auto-update detects 2026.02.01 and updates binary cleanly.
    if let Ok(mut guard) = current_tag.lock() {
        *guard = "2026.02.01".to_owned();
    }
    let updated_ver = engine
        .sidecars()
        .maybe_auto_update_ytdlp(&settings, engine.client(), &cancel)
        .await?;
    assert_eq!(updated_ver.as_deref(), Some("2026.02.01"));

    // Verified ffmpeg extraction succeeds.
    let status_ff = engine
        .install_sidecar(SidecarKind::Ffmpeg, &settings, &cancel)
        .await?;
    assert!(status_ff.installed);
    let ff_installed_path = status_ff.path.ok_or("missing installed ffmpeg path")?;
    assert_eq!(fs::read(ff_installed_path)?, ff_payload);

    // Custom binary override takes precedence over managed path.
    let custom_ff = create_mock_ffmpeg(temp.path())?;
    settings.ffmpeg_custom_path = Some(custom_ff.clone());
    let combined = engine.sidecar_status(&settings).await;
    assert!(combined.ffmpeg.installed);
    assert!(!combined.ffmpeg.managed);
    assert_eq!(combined.ffmpeg.path, Some(custom_ff));
    assert!(combined.ffmpeg.version.is_some());
    Ok(())
}

#[tokio::test]
async fn ytdlp_json_fixtures_cookie_forwarding_and_hybrid_download() -> TestResult {
    // 1) Pure fixture inspection (single video + playlist).
    let video_fixture = serde_json::json!({
        "title": "Sample Conference Talk",
        "ext": "mp4",
        "formats": [
            {
                "format_id": "22",
                "ext": "mp4",
                "height": 720,
                "width": 1280,
                "vcodec": "avc1",
                "acodec": "mp4a",
                "url": "https://cdn.invalid/720p.mp4"
            },
            {
                "format_id": "137",
                "ext": "mp4",
                "height": 1080,
                "width": 1920,
                "vcodec": "avc1.640028",
                "acodec": "none",
                "url": "https://cdn.invalid/1080v.mp4"
            },
            {
                "format_id": "140",
                "ext": "m4a",
                "vcodec": "none",
                "acodec": "mp4a.40.2",
                "url": "https://cdn.invalid/audio.m4a"
            }
        ]
    });
    let page_url = Url::parse("https://video.example/watch?v=abc")?;
    let single_no_ff = parse_ytdlp_json(&page_url, video_fixture.to_string().as_bytes(), false)?;
    assert_eq!(single_no_ff.title, "Sample Conference Talk");
    assert!(single_no_ff.formats.iter().any(|f| f.id == "720p"));
    assert!(!single_no_ff.formats.iter().any(|f| f.id == "1080p"));

    let single_with_ff = parse_ytdlp_json(&page_url, video_fixture.to_string().as_bytes(), true)?;
    assert!(single_with_ff.formats.iter().any(|f| f.id == "1080p"));

    let playlist_fixture = serde_json::json!({
        "_type": "playlist",
        "title": "Rust Lectures",
        "entries": [
            { "id": "ep1", "title": "Ownership", "url": "https://video.example/watch?v=1", "duration": 305.0 },
            { "id": "ep2", "title": "Async Rust", "webpage_url": "https://video.example/watch?v=2", "duration": 640.0 }
        ]
    });
    let playlist_inspected = parse_ytdlp_json(
        &Url::parse("https://video.example/playlist?list=1")?,
        playlist_fixture.to_string().as_bytes(),
        true,
    )?;
    assert_eq!(
        playlist_inspected.playlist_title.as_deref(),
        Some("Rust Lectures")
    );
    assert_eq!(playlist_inspected.playlist_items.len(), 2);
    assert_eq!(
        playlist_inspected.playlist_items[1].filename,
        "Async Rust.mp4"
    );

    // 2) Hybrid native HTTP handoff vs subprocess fallback + Netscape cookies.txt forwarding.
    let server = TestServer::start().await?;
    let temp = tempfile::tempdir()?;
    let direct_file = server.file(FileSpec::random(42, 2048).filename("native-talk.mp4"));
    let expected_direct = direct_file.payload().bytes(0..2048);

    let json_path = temp.path().join("ytdlp-info.json");
    let direct_json = serde_json::json!({
        "title": "Native Direct Video",
        "ext": "mp4",
        "formats": [{
            "format_id": "18",
            "ext": "mp4",
            "height": 720,
            "width": 1280,
            "protocol": "https",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "url": direct_file.url(),
            "http_headers": { "X-Custom-Media": "yes" }
        }]
    });
    fs::write(&json_path, direct_json.to_string())?;

    let cookie_capture = temp.path().join("captured-cookies.txt");
    let sub_payload = b"ID3-MOCK-MP3-PAYLOAD";
    let mock_ytdlp = create_mock_ytdlp(temp.path(), &json_path, sub_payload, &cookie_capture)?;

    let engine = MediaEngine::new(
        HttpDownloader::new()?,
        temp.path(),
        SidecarEndpoints::default(),
    )?;
    let settings = SidecarSettings {
        ytdlp_consent: true,
        ytdlp_custom_path: Some(mock_ytdlp),
        ..SidecarSettings::default()
    };
    let cancel = CancellationToken::new();
    let bw = BandwidthContext::default();

    let mut headers = HeaderMap::new();
    headers.insert(COOKIE, HeaderValue::from_static("auth=tok_999; pref=hd"));
    let watch_url = Url::parse(&server.route("/watch", |_| Reply::html("ok")))?;

    // Inspect via yt-dlp -J subprocess.
    let inspected = engine
        .inspect(&watch_url, &headers, &settings, &cancel)
        .await?;
    assert_eq!(inspected.kind, MediaKind::YtDlp);
    assert_eq!(inspected.title, "Native Direct Video");

    // Verify cookie file captured during inspect contains auth cookie & was 0o600 on Unix.
    let captured = fs::read_to_string(&cookie_capture)?;
    assert!(captured.contains("# Netscape HTTP Cookie File"));
    assert!(captured.contains("auth\ttok_999"));
    #[cfg(unix)]
    assert!(captured.contains("PERMS=600"));

    // Progressive download hands off to native ruscello-http engine (faster segmented/direct HTTP).
    let out_native = engine
        .download(MediaTransferJob {
            url: &watch_url,
            request: &MediaRequest {
                kind: MediaKind::YtDlp,
                format_selector: Some("best".to_owned()),
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("yt-work-native"),
            ready_dir: &temp.path().join("yt-ready-native"),
            filename_hint: None,
            concurrency: 2,
            bandwidth: &bw,
            settings: &settings,
            cancellation: &cancel,
            progress: None,
            on_phase: &|_| {},
            on_warning: &|_| {},
        })
        .await?;
    assert_eq!(fs::read(&out_native)?, expected_direct);
    assert!(!direct_file.requests().is_empty());

    // Audio-only MP3 preset invokes yt-dlp subprocess and parses progress lines.
    let (prog_tx, prog_rx) = watch::channel(DownloadProgress::default());
    let out_sub = engine
        .download(MediaTransferJob {
            url: &watch_url,
            request: &MediaRequest {
                kind: MediaKind::YtDlp,
                format_selector: Some("audio-mp3".to_owned()),
                ..MediaRequest::default()
            },
            session_headers: &headers,
            working_dir: &temp.path().join("yt-work-sub"),
            ready_dir: &temp.path().join("yt-ready-sub"),
            filename_hint: None,
            concurrency: 2,
            bandwidth: &bw,
            settings: &settings,
            cancellation: &cancel,
            progress: Some(&prog_tx),
            on_phase: &|_| {},
            on_warning: &|_| {},
        })
        .await?;
    assert_eq!(fs::read(&out_sub)?, sub_payload);
    assert_eq!(prog_rx.borrow().completed, 100);
    Ok(())
}
