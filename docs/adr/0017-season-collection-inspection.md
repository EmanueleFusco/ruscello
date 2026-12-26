# ADR-0017 — Season collection inspection and explicit episode selection

- Status: Accepted (2026-12-26)

## Context

StreamingCommunity season pages are collections, not downloadable files. A season URL has the path shape
`[/locale/]titles/<id>-<slug>/season-<number>[/]`, optionally on any mirror host. Its Inertia `data-page`
payload contains the season metadata and episode list, while each episode's watch page resolves through the
separate watch → iframe → embed → tokenized HLS chain described in ADR-0016.

Treating a season as a `HostPlugin` resolution would either download the season HTML or eagerly resolve every
episode. Both are wrong: inspection should be cheap and side-effect-free with respect to episode transfers,
and a selected episode must resolve its own short-lived stream tokens only when that download is queued.
The CLI and GUI also need different behavior for the same collection: the CLI can list episodes, but cannot
infer which episodes the user wants; the GUI must let the user choose them explicitly.

## Decision

Add a resolver-local `SeasonPlugin` contract, separate from `HostPlugin::resolve` and `Resolution`.
`Resolver::inspect_season` returns an optional serializable `Season` collection. A `Season` contains its title,
season number, and `SeasonEpisode` values. Each episode contains its stable ID, optional episode number and
name, optional duration in seconds, a watch-page URL, and a filename hint. Inspection does not fetch an episode
watch page or manifest.

The built-in StreamingCommunity season plugin recognizes the path shape above without hard-coded domains and
does not match watch or direct-download paths. It reads `props.title.name` and `props.loadedSeason.episodes`
from the page payload. Episodes with missing IDs or names are skipped, IDs are deduplicated, and a season with
no usable episodes returns `NoDownload`. The site's `duration` value is minutes and is converted to seconds;
an explicit `duration_secs` value is also accepted.

Episode watch URLs are built with URL path/query APIs from the final response origin and locale:
`/<locale>/watch/<title_id>?e=<episode_id>` (or `/watch/<title_id>?e=<episode_id>` without a locale). No stream
token or resolved manifest is stored in the collection.

`EngineHandle` exposes season URL recognition and inspection wrappers so the GUI depends on the engine/core
boundary rather than importing the resolver directly. The GUI probes a season into loading, unavailable, or
verification states. A successful preview lists episode checkboxes, a selected/total count, and select-all and
select-none actions. All episodes are selected initially; selections are keyed by season URL and episode ID.
An empty selection disables submission, including when other inputs are present. Requests are deduplicated by
season/watch URL.

Each selected episode becomes an independent `AddDownload` with `Source::Hoster` pointing to its watch URL,
matching filename and output-filename hints, and an HLS `MediaRequest` using the `best` selector. The existing
ADR-0016 resolution/reroute therefore resolves that watch URL again for every attempt and supplies fresh HLS
tokens. Browser verification continues to use the human-in-the-loop helper from ADR-0004; no challenge is
bypassed automatically.

The CLI `inspect` command lists the season and its episode watch URLs. `get` on a season URL returns the localized
`SeasonSelectionRequired` error instead of downloading the season HTML; episode selection is performed in the
GUI.

## Alternatives

- **Use `HostPlugin::resolve` for a season**: would force a collection into a single `Resolution`, risk downloading
  HTML, and could not represent independently selectable episodes without overloading the resolution contract.
- **Resolve all episodes during inspection**: would cause avoidable requests, expose short-lived tokens in preview
  state, and make selection unnecessarily expensive.
- **Hard-code a StreamingCommunity domain**: mirrors change domains; the existing path-based matching avoids that
  fragility.
- **Let the GUI call the resolver directly**: violates the established engine/core dependency boundary.
- **Automatically download every episode in the CLI**: removes the explicit user choice and can queue an unintended
  batch.
- **Add a new persisted source variant for seasons**: unnecessary because selected episodes use the existing
  `Source::Hoster` re-resolution path.

## Consequences

The resolver gains a small collection-inspection API and serializable metadata types; no new dependency is needed.
The GUI gains episode selection and localized status/summary text, while the CLI gains localized season listing and
an explicit selection error. Offline fixtures cover path recognition, payload filtering/deduplication, empty and
verification responses, and the guarantee that inspection does not resolve episode watch pages. Engine integration
covers selecting one episode and completing its HLS download through the real media pipeline; GUI workflows cover
subset selection, select-none blocking, request metadata, deduplication, and English/Italian rendering.

The collection parser remains dependent on the site's Inertia payload shape. If that shape changes, the plugin
returns `NoDownload` rather than guessing. Season inspection does not change ADR-0016's token-refresh or HLS reroute
behavior, and mid-download token refresh remains deferred as documented there.
