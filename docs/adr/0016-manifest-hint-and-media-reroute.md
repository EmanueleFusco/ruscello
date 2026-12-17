# ADR-0016 — Manifest hints and the media-pipeline reroute for tokenized HLS hosts

## Context

StreamingCommunity-style sites resolve watch pages into tokenized HLS master playlist URLs whose shape
defies extension-based detection: `https://<streaming-host>/playlist/<id>?token=…&expires=…` carries no
`.m3u8` suffix, and the streaming host itself is provided by the page (`scws_url`) rather than fixed.
The media pipeline selects HLS/DASH through `is_hls_url`/`is_manifest_url` (`crates/media/src/net.rs`),
which only look at the URL extension, so such masters would fall through to the generic HTTP path or the
yt-dlp fallback. `HostPlugin::resolve` returns a `Resolution` and cannot express "this URL is not mine",
and `Resolution` is constructed at exactly one site (`ruscello_resolver::http::direct`), while both the
engine (`transfer::run`) and the CLI consume `prepare_http_download`. The media pipeline already
provides AES-128 HLS (key fetch, CBC/PKCS7 decryption), the embed step requires a standard HTTP
`Referer`, and ruscello-http maps 403/410 to `ErrorClass::ExpiredLink`, which the engine's `Refresh`
answers by asking the plugin to re-resolve.

## Decision

Add a resolver-local `ManifestKind` enum (`Hls` for now; `Dash` can follow) and a
`Resolution.manifest: Option<ManifestKind>` hint, re-exported by the engine; the resolver keeps no new
dependency (it does not depend on `ruscello-core`). `prepare_http_download` returns
`Result<Option<ManifestKind>, ResolveError>`. In `transfer::run`, between resolution and download, a
`Some(ManifestKind::Hls)` hint reroutes the transfer into the media pipeline with a forced
`MediaKind::Hls` (extension detection cannot fire), reusing the resolved link's URL and headers and
querying session headers against the resolved URL. HTTP launches carry a media-phase channel; plain
transfers drop the sender and behave exactly as before. The CLI mirrors the same reroute.

The StreamingCommunity builtin (path-based `[/locale/]watch/<id>` match on any host) walks the
watch → iframe → embed → master chain, honours the page-provided `scws_url`, sends the `Referer` each
step requires, appends the `masterPlaylist` token parameters (including the live pages' nested
`params` strings and top-level or nested `expires` in either numeric or string form, skipping empty
`asn`) to the master URL, prefers the `active` stream in the fallback list (never using a stream URL
bare), and returns a `Resolution` with `manifest: Some(ManifestKind::Hls)`, the embed page as
`Referer`, the token expiry, and a title-based filename (series: `SxxEyy` plus the episode name,
falling back to title plus episode name when numbering is missing). A 403/410 during the chain (for
example an expired short-lived embed token) retries the whole chain once from the watch page; if the
refusal persists the status error propagates. The vendored `m3u8-rs` patch additionally tolerates a
non-standard `FORCED` attribute on non-subtitle `EXT-X-MEDIA` renditions (live vixcloud audio lines
include `FORCED=NO`), which upstream rejected by dropping the media line and thereby hiding every
audio group from inspection and download.

Watch pages that resolve to a manifest are inspected through the resolver before choosing a format:
`Resolver::resolves_media_manifest` gates this to plugins that expose adaptive manifests
(`HostPlugin::resolves_manifest`, currently StreamingCommunity), so ordinary hosters keep their
existing preview path. `MediaInspection` carries the original `source_url` and the resolved
`resolved_url`; `inspect_with_kind` forces the hinted `MediaKind` and accepts a title/filename hint,
and resolver headers are merged with session headers. The CLI (`inspect`, `get`) and GUI Add dialog
resolve the watch page first, list the resolved HLS variants as selectable formats, and persist the
chosen `FormatPreset` plus `variant_uri` and title for queued downloads. GUI submissions of watch
pages keep `Source::Hoster` so every attempt re-resolves fresh tokens while the persisted
`MediaRequest` reapplies the chosen quality through the reroute.

HLS inspection probes each variant's media playlist (and the selected audio rendition) to decide
whether separate tracks are mergeable natively, with ffmpeg, or unplayable; unplayable variants are
omitted and inspecting a master whose video variants are all split unmergeable fMP4 returns
`MediaError::FfmpegRequired`. The `best` format points at the highest playable variant. On download,
a persisted `variant_uri` is matched exactly first and, after a token refresh, by unique
host-and-path match ignoring query/fragment (`find_variant`); ambiguous path-only matches fall back
to the selector preset instead of guessing, so a rotated token cannot switch the requested quality.

### Audio/video merge when ffmpeg is unavailable

The previous implementation concatenated only the video track when a split-audio HLS stream was
downloaded without ffmpeg, silently producing a video-only `.ts`. Separate audio and video tracks are
now never dropped. For separate MPEG-TS tracks (`init` absent, no fMP4), a
native remuxer (`crates/media/src/ts.rs`) parses the concatenated tracks, selects one video and one
audio elementary stream from their PAT/PMT, rewrites PIDs and timestamps, interleaves PES units by
decode time, and writes one MPEG-TS file with PAT/PMT and PCR. It only remuxes, never transcodes, and
adds no dependencies; the result is published as `.ts` with
`MediaWarning::FfmpegMissingNativeMerge`. If ffmpeg is present the existing `-c copy` remux to `.mp4`
is unchanged.

When separate tracks cannot be merged natively (for example split fMP4) and ffmpeg is unavailable,
the download falls back to a muxed variant selected by the requested preset at the same height cap
when one exists (`MediaWarning::FfmpegMissingMuxedFallback`); if none exists it fails with
`MediaError::FfmpegRequired`, which the engine maps to `FailureReason::UnsupportedSource` and the
CLI/GUI render as a localized "ffmpeg required" message. `MediaWarning` flows from the media job
through `EngineLog::MediaWarning` to localized CLI stderr warnings and a GUI log/banner message.
Sidecar resolution checks a configured custom path (file or bare command name), then the managed
sidecar, then the system `PATH` (including Windows `PATHEXT` handling); an invalid custom path falls
through instead of hiding a working managed or system binary, so an ffmpeg installed in `PATH`
(Linux or Windows) is discovered even if a stale custom path is configured.

The HTTP path keeps its existing 403/410 `Refresh` → `recover_link` machinery. The media pipeline
does not consume `DownloadOptions.expired_link_resolver`.

### Deferred: mid-download refresh-token recovery (analysis only)

Mid-download token refresh was evaluated and deliberately not implemented.

- **Feasibility**: moderate to high complexity. A 403/410 can occur on a variant playlist, media
  playlist, key, init segment, or segment fetch in `crates/media/src/track.rs`. Recovering in place
  would require the media engine to re-run the watch → embed → master resolution chain (which needs
  the original watch URL, resolver recipes, session state, and potentially the interactive browser
  verification flow) and then rebuild the HLS plan: path-based matching already re-finds the chosen
  variant and audio rendition, but every remaining segment URL carries the rotated `token`/`expires`
  query and must be remapped by index/path to refreshed URLs. The track checkpoint key is currently
  the full media-playlist URL including its query string (`crates/media/src/hls.rs`), so a new token
  would also change the staging key and discard resumable segments unless the key were made
  query-insensitive (with a migration/compatibility decision for existing staging).
- **Architecture**: `MediaTransferJob` is a media-crate type with synchronous phase/warning
  callbacks and no resolver dependency; the engine would have to thread an async refresh closure (or
  wrap the media download in an engine-level retry) only for `Source::Hoster` reroutes. Direct
  `Source::Media` manifests and CLI `get --format` on a direct manifest do not carry a watch URL to
  re-resolve.
- **Value**: low today. Live tokens observed on StreamingCommunity expire roughly two months after
  issue; a full episode/movie downloads in minutes. A refusal is recoverable by restarting or
  re-adding the download (which resolves fresh tokens), although checkpoint resume currently starts
  over because of the query-bearing key. The short-lived embed token is already covered by the
  one-shot whole-chain retry during resolution.
- **Decision**: defer until real expiry-related failures are observed or token lifetimes shorten.
  If implemented later, the minimal shape is a one-shot engine-level retry on `MediaError::HttpStatus`
  401/403/410 using fresh resolution, with query-insensitive track keys and path/sequence-matched
  refreshed segment plans; infinite retry loops must be avoided and `VerificationRequired` must still
  surface to the browser helper.

## Alternatives

- **Hint enum in `ruscello-core`**: the resolver does not depend on core; this would add a dependency
  edge for one enum.
- **Scheduler-level reroute**: resolution is expensive and happens inside the worker; the scheduler
  cannot know the manifest kind before resolving.
- **Extension/HEAD content-type sniffing at reroute time**: an extra round-trip; tokenized URLs may
  answer 403 to HEAD; fragile.
- **`manifest` field on `DownloadOptions` (ruscello-http)**: wrong dependency direction — http must not
  depend on the resolver.
- **Media engine auto-detecting HLS by parsing content**: pipeline selection happens before any fetch,
  and content sniffing would duplicate the hint's role.
- **StreamingCommunity as a TOML recipe**: the chain needs JS-object extraction, a dynamic streaming
  host, Referer handling and filename logic — beyond declarative recipes (M5.3).
- **A new `Source::StreamingCommunity` variant**: persisted-source churn; `Http`/`Hoster` plus
  re-resolution already covers restarts.

## Consequences

StreamingCommunity and future tokenized-HLS hosts get the media pipeline through the hint alone. The
change adds one field to `Resolution` (single construction site) and changes the
`prepare_http_download` signature at its three call sites. HTTP launches gain a phase channel with no
behaviour change for plain downloads (the sender is dropped, so no phase transition is observed; an
end-to-end control test covers this).

Documented limitations: the website itself does not expose a resolution picker, so the selector
mirrors the variants present in the master playlist (720p/480p on the observed live pages) with the
media pipeline's existing presets; `best` resolves to the highest playable variant at inspection
time, while an explicit `best` selector without a persisted variant URI selects the first raw variant
(which can differ when a master mixes playable and unplayable variants); a token refusal after the
media reroute is not renewed in place because the media pipeline does not consume
`expired_link_resolver` (re-adding or restarting re-resolves the chain fresh; master tokens live
about two months, and the one-shot chain retry covers the short-lived embed token; mid-download
refresh is analysed above and deferred); and because a plugin cannot declare "not mine", the SC
plugin falls back to the generic HTML resolver when a watch-shaped URL carries no `data-page`
payload. When ffmpeg is absent, separate MPEG-TS tracks are merged natively to `.ts` (slower than
`-c copy` to `.mp4` and not remuxed by the app afterwards) and non-TS split tracks fall back to a
muxed variant or fail with a localized ffmpeg-required error instead of producing video-only output.

The embed `Referer` is a standard HTTP header required by the site — no CAPTCHA solving, JA3
spoofing, or stealth browsing (AGENTS.md rule 2); Cloudflare challenges surface through the existing
`VerificationRequired` → browser-helper flow (ADR-0004). No new dependencies are introduced.