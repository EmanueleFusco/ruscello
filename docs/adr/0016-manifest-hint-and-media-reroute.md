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
`params` strings, skipping empty `asn`) to the master URL, prefers the `active` stream in the fallback
list (never using a stream URL bare), and returns a `Resolution` with `manifest: Some(ManifestKind::Hls)`,
the embed page as `Referer`, the token expiry, and a title-based filename (series: `SxxEyy` plus the
episode name, falling back to title plus episode name when numbering is missing). A 403/410 during the
chain (for example an expired short-lived embed token) retries the whole chain once from the watch page;
if the refusal persists the status error propagates.

The HTTP path keeps its existing 403/410 `Refresh` → `recover_link` machinery. The media pipeline does
not consume `DownloadOptions.expired_link_resolver`, so a token refusal after the reroute is not renewed
in place; restarting or re-adding the download re-resolves the chain with fresh tokens (master tokens
live about two months).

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

Documented limitations: there is no quality selector this iteration (the master playlist is consumed
with the media pipeline's default selection); series masters with separate audio tracks need ffmpeg for
muxing and degrade to silent video-only `.ts` without it (the absence of ffmpeg is not surfaced as a
per-download warning this iteration); a token refusal after the media reroute is not renewed in place
because the media pipeline does not consume `expired_link_resolver` (re-adding or restarting
re-resolves the chain fresh; master tokens live about two months, and the one-shot chain retry covers
the short-lived embed token); and because a plugin cannot declare "not mine", the SC plugin falls back
to the generic HTML resolver when a watch-shaped URL carries no `data-page` payload.

The embed `Referer` is a standard HTTP header required by the site — no CAPTCHA solving, JA3
spoofing, or stealth browsing (AGENTS.md rule 2); Cloudflare challenges surface through the existing
`VerificationRequired` → browser-helper flow (ADR-0004). No new dependencies are introduced.