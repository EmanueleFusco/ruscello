use std::{
    sync::LazyLock,
    time::{Duration, SystemTime},
};

use regex::Regex;
use reqwest::{
    StatusCode, Url,
    header::{self, HeaderMap, HeaderValue},
};
use scraper::Html;

use crate::{
    Context, CrawlerPlugin, HostPlugin, HosterLimits, ManifestKind, PageAnalysis, Resolution,
    ResolveError, ResolveFuture, Season, SeasonEpisode, SeasonPlugin, grabber, http,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    FuckingFast,
    XFileSharing,
    Pixeldrain,
    Gofile,
    MediaFire,
    GoogleDrive,
    Dropbox,
    OneDrive,
    GitHubReleases,
    SourceForge,
    InternetArchive,
    StreamingCommunity,
}

impl Builtin {
    pub const ALL: [Self; 12] = [
        Self::FuckingFast,
        Self::XFileSharing,
        Self::Pixeldrain,
        Self::Gofile,
        Self::MediaFire,
        Self::GoogleDrive,
        Self::Dropbox,
        Self::OneDrive,
        Self::GitHubReleases,
        Self::SourceForge,
        Self::InternetArchive,
        Self::StreamingCommunity,
    ];

    pub(crate) fn collection(self, url: &Url) -> bool {
        match self {
            Self::GitHubReleases => !url.path().contains("/releases/download/"),
            Self::InternetArchive => url.path().starts_with("/details/"),
            _ => false,
        }
    }

    async fn run(self, ctx: &Context, url: &Url) -> Result<Resolution, ResolveError> {
        let result = match self {
            Self::FuckingFast => {
                if url.path().starts_with("/dl/") {
                    url.clone()
                } else {
                    fuckingfast(ctx, url).await?
                }
            }
            Self::XFileSharing => xfilesharing(ctx, url).await?,
            Self::Pixeldrain => pixel_url(url)?,
            Self::Gofile => return gofile(ctx, url).await,
            Self::MediaFire => {
                let response = ctx.get(url.clone()).send().await?;
                let base = response.url().clone();
                let body = http::page(response).await?;
                selected_link(&base, &body, "#downloadButton[href], a.input[href]")
                    .ok_or(ResolveError::NoDownload)?
            }
            Self::GoogleDrive => drive(ctx, url).await?,
            Self::Dropbox => with_query(url, "dl", "1"),
            Self::OneDrive => onedrive(ctx, url).await?,
            Self::GitHubReleases | Self::InternetArchive if self.collection(url) => {
                return Err(ResolveError::NoDownload);
            }
            Self::GitHubReleases | Self::InternetArchive => url.clone(),
            Self::SourceForge => {
                let path = url
                    .path()
                    .strip_prefix("/projects/")
                    .ok_or(ResolveError::InvalidLink)?;
                let (project, file) = path.split_once("/files/").ok_or(ResolveError::NoDownload)?;
                let file = file
                    .strip_suffix("/download")
                    .ok_or(ResolveError::NoDownload)?;
                Url::parse(&format!(
                    "https://downloads.sourceforge.net/project/{project}/{file}"
                ))
                .map_err(|_| ResolveError::InvalidLink)?
            }
            Self::StreamingCommunity => return streaming_community(ctx, url).await,
        };
        let mut resolution = ctx.direct(result, url, self.limits());
        if self == Self::FuckingFast && !url.path().starts_with("/dl/") {
            resolution.expires = SystemTime::now().checked_add(Duration::from_secs(23 * 3600));
        }
        if self == Self::Pixeldrain
            && let Ok(Some(account)) = ctx.account("pixeldrain.com").await
        {
            let mut auth = HeaderValue::from_str(&format!("Bearer {}", account.password))
                .map_err(|_| ResolveError::InvalidAccount)?;
            auth.set_sensitive(true);
            resolution.headers.insert(header::AUTHORIZATION, auth);
        }
        Ok(resolution)
    }
}

impl HostPlugin for Builtin {
    fn name(&self) -> &str {
        match self {
            Self::FuckingFast => "fuckingfast",
            Self::XFileSharing => "XFileSharing",
            Self::Pixeldrain => "Pixeldrain",
            Self::Gofile => "Gofile",
            Self::MediaFire => "MediaFire",
            Self::GoogleDrive => "Google Drive",
            Self::Dropbox => "Dropbox",
            Self::OneDrive => "OneDrive",
            Self::GitHubReleases => "GitHub Releases",
            Self::SourceForge => "SourceForge",
            Self::InternetArchive => "Internet Archive",
            Self::StreamingCommunity => "StreamingCommunity",
        }
    }

    fn matches(&self, url: &Url) -> bool {
        let host = url
            .host_str()
            .unwrap_or_default()
            .trim_start_matches("www.");
        let path = url.path();
        match self {
            Self::FuckingFast => is_fuckingfast_host(url) && path != "/",
            Self::XFileSharing => host == "datanodes.to" && path != "/",
            Self::Pixeldrain => {
                matches!(host, "pixeldrain.com" | "pixeldrain.net") && path.starts_with("/u/")
            }
            Self::Gofile => host == "gofile.io" && path.starts_with("/d/"),
            Self::MediaFire => host == "mediafire.com" && path.starts_with("/file/"),
            Self::GoogleDrive => {
                host == "drive.google.com"
                    && (path.starts_with("/file/d/") || matches!(path, "/open" | "/uc"))
            }
            Self::Dropbox => {
                host == "dropbox.com" && (path.starts_with("/s/") || path.starts_with("/scl/fi/"))
            }
            Self::OneDrive => {
                matches!(host, "1drv.ms" | "onedrive.live.com")
                    && (path != "/" || url.query().is_some())
            }
            Self::GitHubReleases => {
                host == "github.com" && (path.ends_with("/releases") || path.contains("/releases/"))
            }
            Self::SourceForge => {
                host == "sourceforge.net"
                    && path.starts_with("/projects/")
                    && path.ends_with("/download")
            }
            Self::InternetArchive => {
                host == "archive.org"
                    && (path.starts_with("/details/") || path.starts_with("/download/"))
            }
            Self::StreamingCommunity => is_streaming_community_watch(url),
        }
    }

    fn limits(&self) -> HosterLimits {
        match self {
            Self::XFileSharing | Self::Gofile => HosterLimits::SERIAL,
            _ => HosterLimits::default(),
        }
    }

    fn resolves_manifest(&self) -> bool {
        matches!(self, Self::StreamingCommunity)
    }

    fn resolve<'a>(&'a self, ctx: &'a Context, url: &'a Url) -> ResolveFuture<'a, Resolution> {
        Box::pin(self.run(ctx, url))
    }
}

fn selected_link(base: &Url, body: &str, selector: &str) -> Option<Url> {
    http::join(
        base,
        http::first(&Html::parse_document(body), selector)?.attr("href")?,
    )
}

static OPEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"window\s*\.\s*open\s*\(\s*["']([^"']+)["']"#).ok());

pub const FUCKINGFAST_HOSTS: [&str; 4] = [
    "fuckingfast.co",
    "www.fuckingfast.co",
    "dl.fuckingfast.co",
    "www.dl.fuckingfast.co",
];

fn is_fuckingfast_host(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| FUCKINGFAST_HOSTS.contains(&host.trim_end_matches('.')))
}

fn is_fuckingfast_dl(source: &Url, url: &Url) -> bool {
    url.path().starts_with("/dl/")
        && (url.origin() == source.origin()
            || (url.scheme() == source.scheme()
                && is_fuckingfast_host(source)
                && is_fuckingfast_host(url)))
}

fn fuckingfast_redirect(source: &Url, base: &Url, response: &reqwest::Response) -> Option<Url> {
    ["hx-redirect", "location"].into_iter().find_map(|name| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| http::join(base, value))
            .filter(|url| is_fuckingfast_dl(source, url))
    })
}

pub(crate) fn fuckingfast_hx_post(base: &Url, body: &str) -> Option<Url> {
    let document = Html::parse_document(body);
    let element = http::first(&document, "a[hx-post], button[hx-post], [hx-post]")?;
    http::join(base, element.attr("hx-post")?).filter(|url| url.origin() == base.origin())
}

async fn check_fuckingfast_response(
    source: &Url,
    response: reqwest::Response,
) -> Result<Result<Url, (Url, String)>, ResolveError> {
    let base = response.url().clone();
    if let Err(error) = http::status(&response) {
        if http::is_html(&response) {
            http::page(response).await?;
        }
        return Err(error);
    }
    if is_fuckingfast_dl(source, &base) {
        return Ok(Ok(base));
    }
    if let Some(url) = fuckingfast_redirect(source, &base, &response) {
        return Ok(Ok(url));
    }
    let body = http::page(response).await?;
    if let Some(url) = fuckingfast_link(source, &base, &body) {
        return Ok(Ok(url));
    }
    Ok(Err((base, body)))
}

async fn fuckingfast(ctx: &Context, source: &Url) -> Result<Url, ResolveError> {
    let response = ctx.get(source.clone()).send().await?;
    let (base, body) = match check_fuckingfast_response(source, response).await? {
        Ok(url) => return Ok(url),
        Err(page) => page,
    };
    let endpoint = fuckingfast_hx_post(&base, &body).ok_or(ResolveError::NoDownload)?;
    let post_response = ctx
        .post(endpoint)
        .header("hx-request", "true")
        .header(header::REFERER, base.as_str())
        .send()
        .await?;
    match check_fuckingfast_response(source, post_response).await? {
        Ok(url) => Ok(url),
        Err(_) => Err(ResolveError::NoDownload),
    }
}

pub(crate) fn fuckingfast_link(source: &Url, base: &Url, body: &str) -> Option<Url> {
    OPEN.as_ref()?.captures_iter(body).find_map(|capture| {
        http::join(base, capture.get(1)?.as_str()).filter(|url| is_fuckingfast_dl(source, url))
    })
}

pub(crate) fn browser_direct_link(base: &Url, body: &str) -> Option<Url> {
    if Builtin::MediaFire.matches(base) {
        selected_link(base, body, "#downloadButton[href], a.input[href]")
    } else {
        selected_link(base, body, "a[download][href]")
    }
}

async fn xfilesharing(ctx: &Context, source: &Url) -> Result<Url, ResolveError> {
    let response = ctx.get(source.clone()).send().await?;
    follow_xfs(ctx, response).await
}

pub(crate) async fn resolve_generic_html(
    ctx: &Context,
    base: &Url,
    body: &str,
) -> Result<Option<Url>, ResolveError> {
    if let Some(url) = browser_direct_link(base, body) {
        return Ok(Some(url));
    }
    match xfs_step(base, body) {
        Ok((XfsStep::Link(url), delay)) => {
            ctx.wait(delay).await?;
            Ok(Some(url))
        }
        Ok((XfsStep::Form(form), delay)) => {
            ctx.wait(delay).await?;
            let response = form.send(ctx, base).await?;
            follow_xfs(ctx, response).await.map(Some)
        }
        Err(ResolveError::VerificationRequired) => Err(ResolveError::VerificationRequired),
        Err(_) => Ok(None),
    }
}

const COUNTDOWN_SELECTOR: &str = "download-countdown, #download-countdown, .download-countdown";

pub(crate) fn is_countdown_page(body: &str) -> bool {
    let document = Html::parse_document(body);
    http::first(&document, COUNTDOWN_SELECTOR).is_some()
}

pub(crate) fn has_countdown_captcha(body: &str) -> bool {
    let document = Html::parse_document(body);
    let Ok(selector) = scraper::Selector::parse(COUNTDOWN_SELECTOR) else {
        return false;
    };
    document.select(&selector).any(|element| {
        element.attr("data-has-captcha") == Some("true")
            || element.attr(":has-captcha") == Some("true")
    })
}

async fn follow_xfs(ctx: &Context, mut response: reqwest::Response) -> Result<Url, ResolveError> {
    for _ in 0..4 {
        let base = response.url().clone();
        if !http::is_html(&response) {
            http::status(&response)?;
            return Ok(base);
        }
        let body = http::page(response).await?;
        let (form, delay) = xfs_step(&base, &body)?;
        match form {
            XfsStep::Link(url) => {
                ctx.wait(delay).await?;
                return Ok(url);
            }
            XfsStep::Form(form) => {
                ctx.wait(delay).await?;
                response = form.send(ctx, &base).await?;
            }
        }
    }
    Err(ResolveError::NoDownload)
}

enum XfsStep {
    Link(Url),
    Form(http::Form),
}

fn xfs_step(base: &Url, body: &str) -> Result<(XfsStep, Duration), ResolveError> {
    let document = Html::parse_document(body);
    let countdown = http::first(
        &document,
        "#countdown [data-seconds], #countdown span, #countdown, #seconds, [data-countdown]",
    );
    let delay = countdown
        .map(|element| {
            let value = element
                .attr("data-seconds")
                .or_else(|| element.attr("data-countdown"))
                .map_or_else(|| element.text().collect::<String>(), str::to_owned);
            value
                .split(|ch: char| !ch.is_ascii_digit())
                .find(|part| !part.is_empty())
                .and_then(|part| part.parse::<u64>().ok())
                .filter(|seconds| *seconds <= 3600)
                .map(Duration::from_secs)
                .ok_or(ResolveError::NoDownload)
        })
        .transpose()?
        .unwrap_or_default();
    if let Some(url) = http::first(
        &document,
        "a#downloadbtn[href], a#downloadlink[href], a#direct_link[href]",
    )
    .and_then(|element| http::join(base, element.attr("href")?))
    {
        return Ok((XfsStep::Link(url), delay));
    }
    for (operation, button) in [
        ("download2", "#downloadbtn"),
        ("download1", "#method_free, [name=method_free]"),
    ] {
        let selector = format!("form:has(input[name=op][value={operation}])");
        if let Some(form) = http::first(&document, &selector) {
            let query = scraper::Selector::parse(button).map_err(|_| ResolveError::NoDownload)?;
            let clicked = form.select(&query).next().map(|_| button);
            return Ok((
                XfsStep::Form(http::Form::read(&document, base, &selector, clicked)?),
                delay,
            ));
        }
    }
    if http::first(&document, COUNTDOWN_SELECTOR).is_some() {
        return Err(ResolveError::VerificationRequired);
    }
    Err(ResolveError::NoDownload)
}

fn pixel_url(url: &Url) -> Result<Url, ResolveError> {
    let id = url
        .path()
        .strip_prefix("/u/")
        .and_then(|path| path.split('/').next())
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .ok_or(ResolveError::InvalidLink)?;
    Url::parse(&format!("https://pixeldrain.com/api/file/{id}?download"))
        .map_err(|_| ResolveError::InvalidLink)
}

fn with_query(url: &Url, key: &str, value: &str) -> Url {
    let retained: Vec<_> = url
        .query_pairs()
        .filter(|(name, _)| name != key)
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    let mut url = url.clone();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(retained)
        .append_pair(key, value);
    url
}

async fn onedrive(ctx: &Context, source: &Url) -> Result<Url, ResolveError> {
    let direct = with_query(source, "download", "1");
    if source.host_str() != Some("1drv.ms") {
        return Ok(direct);
    }
    let response = ctx.get(direct).send().await?;
    let final_url = response.url().clone();
    if !http::is_html(&response) {
        http::status(&response)?;
        return Ok(final_url);
    }
    let body = http::page(response).await?;
    if final_url.host_str() != Some("onedrive.live.com") {
        return Err(ResolveError::NoDownload);
    }
    Ok(selected_link(&final_url, &body, "a[download][href]")
        .unwrap_or_else(|| with_query(&final_url, "download", "1")))
}

async fn drive(ctx: &Context, source: &Url) -> Result<Url, ResolveError> {
    let url = drive_url(source)?;
    let response = ctx.get(url).send().await?;
    let base = response.url().clone();
    http::status(&response)?;
    if !http::is_html(&response) {
        return Ok(base);
    }
    let body = http::page(response).await?;
    if !matches!(
        base.host_str(),
        Some("drive.usercontent.google.com" | "drive.google.com")
    ) {
        return Err(ResolveError::VerificationRequired);
    }
    let response = drive_form(&base, &body)?.send(ctx, &base).await?;
    http::status(&response)?;
    if http::is_html(&response) {
        return Err(ResolveError::NoDownload);
    }
    Ok(response.url().clone())
}

fn drive_form(base: &Url, body: &str) -> Result<http::Form, ResolveError> {
    http::Form::read(
        &Html::parse_document(body),
        base,
        "form#download-form",
        None,
    )
}

fn drive_url(source: &Url) -> Result<Url, ResolveError> {
    let id = source
        .path()
        .strip_prefix("/file/d/")
        .and_then(|path| path.split('/').next())
        .map(str::to_owned)
        .or_else(|| {
            source
                .query_pairs()
                .find(|(key, _)| key == "id")
                .map(|(_, value)| value.into_owned())
        })
        .filter(|id| !id.is_empty())
        .ok_or(ResolveError::NoDownload)?;
    let mut url = Url::parse("https://drive.usercontent.google.com/download")
        .map_err(|_| ResolveError::InvalidLink)?;
    url.query_pairs_mut()
        .append_pair("id", &id)
        .append_pair("export", "download");
    if let Some((_, key)) = source.query_pairs().find(|(name, _)| name == "resourcekey") {
        url.query_pairs_mut().append_pair("resourcekey", &key);
    }
    Ok(url)
}

async fn gofile(ctx: &Context, source: &Url) -> Result<Resolution, ResolveError> {
    let (account, body) = gofile_contents(ctx, source).await?;
    let mut result = gofile_link(ctx, source, &body)?;
    let mut cookie = HeaderValue::from_str(&format!("accountToken={}", account.password))
        .map_err(|_| ResolveError::InvalidAccount)?;
    cookie.set_sensitive(true);
    result.headers.insert(header::COOKIE, cookie);
    Ok(result)
}

async fn gofile_contents(
    ctx: &Context,
    source: &Url,
) -> Result<(crate::HosterCredentials, String), ResolveError> {
    let account = ctx
        .account("gofile.io")
        .await?
        .ok_or(ResolveError::AccountRequired)?;
    let id = source
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|id| !id.is_empty())
        .ok_or(ResolveError::InvalidLink)?;
    let mut api =
        Url::parse("https://api.gofile.io/contents/").map_err(|_| ResolveError::InvalidLink)?;
    api.path_segments_mut()
        .map_err(|_| ResolveError::InvalidLink)?
        .pop_if_empty()
        .push(id);
    let response = ctx.get(api).bearer_auth(&account.password).send().await?;
    if response.status() == StatusCode::UNAUTHORIZED {
        return Err(ResolveError::AccountRequired);
    }
    let body = http::body(response, http::PAGE_LIMIT).await?;
    Ok((account, body))
}

fn gofile_link(ctx: &Context, source: &Url, body: &str) -> Result<Resolution, ResolveError> {
    let data = gofile_data(body)?;
    let selected = source
        .query_pairs()
        .find(|(name, _)| name == "file")
        .map(|(_, value)| value);
    let child = data["children"].as_object().and_then(|children| {
        if let Some(selected) = selected {
            children.get(selected.as_ref())
        } else if children.len() == 1 {
            children.values().next()
        } else {
            None
        }
    });
    let file = if data["link"].is_string() {
        &data
    } else {
        child.ok_or(ResolveError::NoDownload)?
    };
    let target = file["link"]
        .as_str()
        .and_then(|value| http::join(source, value))
        .filter(|url| {
            url.scheme() == "https"
                && url
                    .host_str()
                    .is_some_and(|host| host.ends_with(".gofile.io"))
        })
        .ok_or(ResolveError::NoDownload)?;
    let mut result = ctx.direct(target, source, HosterLimits::SERIAL);
    result.filename = file["name"].as_str().map(str::to_owned);
    Ok(result)
}

fn gofile_data(body: &str) -> Result<serde_json::Value, ResolveError> {
    let mut value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| ResolveError::NoDownload)?;
    match value["status"].as_str() {
        Some("ok") => Ok(value["data"].take()),
        Some("error-notPremium" | "error-token") => Err(ResolveError::AccountRequired),
        _ => Err(ResolveError::NoDownload),
    }
}

pub(crate) async fn inspect_gofile(
    ctx: &Context,
    source: &Url,
) -> Result<PageAnalysis, ResolveError> {
    let (_, body) = gofile_contents(ctx, source).await?;
    let data = gofile_data(&body)?;
    let Some(children) = data["children"]
        .as_object()
        .filter(|children| children.len() > 1)
    else {
        return Ok(PageAnalysis::hoster(source.clone(), Builtin::Gofile.name()));
    };
    let candidates = children
        .iter()
        .take(400)
        .filter(|(_, child)| child["link"].is_string())
        .map(|(id, child)| {
            grabber::hoster_candidate(
                with_query(source, "file", id),
                child["name"].as_str(),
                child["size"].as_u64(),
            )
        })
        .collect();
    let title = data["name"]
        .as_str()
        .unwrap_or(Builtin::Gofile.name())
        .to_owned();
    Ok(PageAnalysis::Page { title, candidates })
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StreamingCommunitySeason;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SeasonTarget {
    title_id: String,
    number: u64,
}

fn is_locale_segment(segment: &str) -> bool {
    segment.len() == 2 && segment.bytes().all(|byte| byte.is_ascii_alphabetic())
}

/// Parses `[/locale/]titles/<id>-<slug>/season-<number>[/]` without relying on
/// a particular mirror domain. Watch and direct-download paths cannot match.
fn streaming_community_season_target(url: &Url) -> Option<SeasonTarget> {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    let mut segments: Vec<&str> = url.path_segments()?.collect();
    if segments.last().is_some_and(|segment| segment.is_empty()) {
        segments.pop();
    }
    if segments
        .first()
        .is_some_and(|segment| is_locale_segment(segment))
    {
        segments.remove(0);
    }
    if segments.len() != 3 || segments[0] != "titles" {
        return None;
    }
    let (title_id, slug) = segments[1].split_once('-')?;
    if title_id.is_empty() || !title_id.bytes().all(|byte| byte.is_ascii_digit()) || slug.is_empty()
    {
        return None;
    }
    let number = segments[2].strip_prefix("season-")?;
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(SeasonTarget {
        title_id: title_id.to_owned(),
        number: number.parse().ok()?,
    })
}

/// StreamingCommunity mirrors change domain often, so the plugin identifies the
/// site by its watch-page path shape — `[/locale/]watch/<digits>[/]` on any
/// host — instead of hard-coded domains (ADR-0016).
fn is_streaming_community_watch(url: &Url) -> bool {
    let mut segments = url.path_segments().into_iter().flatten();
    // Optional two-letter locale prefix (`/it/watch/...`); `watch` itself is
    // five letters, so it can never be mistaken for a locale. Only skip the
    // first segment when it actually is a locale.
    let first = segments.next();
    let watch = if first.is_some_and(|segment| {
        segment.len() == 2 && segment.bytes().all(|byte| byte.is_ascii_alphabetic())
    }) {
        segments.next()
    } else {
        first
    };
    if watch != Some("watch") {
        return false;
    }
    let identifier = segments
        .next()
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()));
    identifier && matches!(segments.next(), None | Some("")) && segments.next().is_none()
}

/// Extracts the `props` object from the first `data-page` JSON attribute of a
/// watch page (scraper already decodes the HTML entities inside attributes).
/// Returns `None` when the page carries no usable StreamingCommunity payload.
fn watch_props(body: &str) -> Option<serde_json::Value> {
    let document = Html::parse_document(body);
    let selector = scraper::Selector::parse("[data-page]").ok()?;
    document.select(&selector).find_map(|element| {
        let value: serde_json::Value = serde_json::from_str(element.attr("data-page")?).ok()?;
        let props = value.get("props")?.as_object()?;
        let usable = props
            .get("embedUrl")
            .and_then(serde_json::Value::as_str)
            .is_some();
        usable.then(|| serde_json::Value::Object(props.clone()))
    })
}

/// First `iframe[src]` of an iframe page, resolved against its final URL.
/// Kept out of the async chain: the scraper document is not `Send`.
fn first_iframe_src(base: &Url, body: &str) -> Option<Url> {
    let document = Html::parse_document(body);
    let selector = scraper::Selector::parse("iframe[src]").ok()?;
    document
        .select(&selector)
        .find_map(|element| http::join(base, element.attr("src")?))
}

/// Episode metadata of a series watch page (`props.episode`).
#[derive(Debug, Default)]
struct StreamingCommunityEpisode {
    identifier: Option<String>,
    name: Option<String>,
    number: Option<u64>,
    season: Option<u64>,
}

/// Filename of the resolved download: `{title}` for movies, `{title} SxxEyy`
/// (plus the episode name when present) for series. Only whitespace is
/// normalised here; OS-level sanitisation happens downstream.
fn streaming_community_filename(
    title: Option<&str>,
    episode: Option<&StreamingCommunityEpisode>,
) -> Option<String> {
    let title = title
        .map(normalise_whitespace)
        .filter(|title| !title.is_empty());
    // Movies (no episode) keep the plain title.
    let Some(episode) = episode else {
        return title;
    };
    let name = episode
        .name
        .as_deref()
        .map(normalise_whitespace)
        .filter(|name| !name.is_empty());
    let (Some(number), Some(season)) = (episode.number, episode.season) else {
        // Series metadata without season/episode numbers keeps the title and
        // the episode name instead of dropping the episode information.
        return match (title, name) {
            (Some(title), Some(name)) => Some(format!("{title} {name}")),
            (title, name) => title.or(name),
        };
    };
    let suffix = match name {
        Some(name) => format!(" S{season:02}E{number:02} {name}"),
        None => format!(" S{season:02}E{number:02}"),
    };
    Some(
        format!("{}{suffix}", title.unwrap_or_default())
            .trim()
            .to_owned(),
    )
    .filter(|name| !name.is_empty())
}

fn normalise_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn json_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse::<u64>().ok()))
}

fn streaming_community_watch_url(final_url: &Url, title_id: &str, episode_id: &str) -> Url {
    let locale = final_url.path_segments().and_then(|mut segments| {
        let first = segments.next()?;
        is_locale_segment(first).then(|| first.to_owned())
    });
    let path = match locale {
        Some(locale) => format!("/{locale}/watch/{title_id}"),
        None => format!("/watch/{title_id}"),
    };
    let mut watch = final_url.clone();
    watch.set_path(&path);
    watch.set_query(None);
    watch.set_fragment(None);
    with_query(&watch, "e", episode_id)
}

/// Converts the Inertia `data-page` payload into a season collection. The
/// payload's `duration` is minutes; `duration_secs` is kept for callers that
/// already provide an explicit seconds value.
fn parse_streaming_community_season(
    body: &str,
    final_url: &Url,
    target: &SeasonTarget,
) -> Option<Season> {
    let document = Html::parse_document(body);
    let selector = scraper::Selector::parse("[data-page]").ok()?;
    document.select(&selector).find_map(|element| {
        let value: serde_json::Value = serde_json::from_str(element.attr("data-page")?).ok()?;
        let props = value.get("props")?.as_object()?;
        let loaded = props.get("loadedSeason")?.as_object()?;
        let episodes = loaded.get("episodes")?.as_array()?;
        let title = props
            .get("title")?
            .get("name")?
            .as_str()
            .map(normalise_whitespace)
            .filter(|title| !title.is_empty())?;
        let number = loaded
            .get("number")
            .and_then(json_u64)
            .unwrap_or(target.number);
        let mut seen = std::collections::HashSet::new();
        let episodes: Vec<SeasonEpisode> = episodes
            .iter()
            .filter_map(|episode| {
                let id = query_value(episode.get("id")?)?.trim().to_owned();
                if id.is_empty() {
                    return None;
                }
                let name = episode
                    .get("name")?
                    .as_str()
                    .map(normalise_whitespace)
                    .filter(|name| !name.is_empty())?;
                if !seen.insert(id.clone()) {
                    return None;
                }
                let episode_number = episode.get("number").and_then(json_u64);
                let duration_secs = episode.get("duration_secs").and_then(json_u64).or_else(|| {
                    episode
                        .get("duration")
                        .and_then(json_u64)
                        .and_then(|minutes| minutes.checked_mul(60))
                });
                let metadata = StreamingCommunityEpisode {
                    identifier: Some(id.clone()),
                    name: Some(name.clone()),
                    number: episode_number,
                    season: Some(number),
                };
                let filename = streaming_community_filename(Some(&title), Some(&metadata))
                    .unwrap_or_else(|| name.clone());
                let watch_url =
                    streaming_community_watch_url(final_url, &target.title_id, &id).into();
                Some(SeasonEpisode {
                    id,
                    number: episode_number,
                    name,
                    duration_secs,
                    watch_url,
                    filename,
                })
            })
            .collect();
        (!episodes.is_empty()).then_some(Season {
            title,
            number,
            episodes,
        })
    })
}

async fn streaming_community_season(ctx: &Context, source: &Url) -> Result<Season, ResolveError> {
    let target = streaming_community_season_target(source).ok_or(ResolveError::NoDownload)?;
    let response = ctx.get(source.clone()).send().await?;
    let final_url = response.url().clone();
    let body = http::page(response).await?;
    parse_streaming_community_season(&body, &final_url, &target).ok_or(ResolveError::NoDownload)
}

impl SeasonPlugin for StreamingCommunitySeason {
    fn name(&self) -> &str {
        "StreamingCommunity"
    }

    fn matches(&self, url: &Url) -> bool {
        streaming_community_season_target(url).is_some()
    }

    fn inspect<'a>(&'a self, ctx: &'a Context, url: &'a Url) -> ResolveFuture<'a, Season> {
        Box::pin(streaming_community_season(ctx, url))
    }
}

/// Resolves a StreamingCommunity watch page to its tokenised HLS master
/// playlist: watch → `data-page` props → iframe → embed (Referer-required) →
/// master. A 403/410 from any step retries the whole chain once from the watch
/// page to renew the short-lived embed token; if the refusal persists the
/// status error propagates. `VerificationRequired` browser-assists and only a
/// watch page without StreamingCommunity props falls back to the generic HTML
/// behaviour (ADR-0016).
async fn streaming_community(ctx: &Context, source: &Url) -> Result<Resolution, ResolveError> {
    match streaming_community_once(ctx, source).await {
        Err(ResolveError::Status(StatusCode::FORBIDDEN | StatusCode::GONE)) => {
            tracing::debug!(
                "StreamingCommunity chain token was refused; retrying from the watch page"
            );
            streaming_community_once(ctx, source).await
        }
        result => result,
    }
}

async fn streaming_community_once(ctx: &Context, source: &Url) -> Result<Resolution, ResolveError> {
    let response = ctx.get(source.clone()).send().await?;
    let watch = response.url().clone();
    if !http::is_html(&response) {
        http::status(&response)?;
        return Ok(ctx.direct(watch, source, HosterLimits::default()));
    }
    let body = http::body(response, http::PAGE_LIMIT).await?;
    let Some(props) = watch_props(&body) else {
        // Not a StreamingCommunity page after all: keep the generic behaviour.
        return generic_html_fallback(ctx, &watch, &body).await;
    };
    // The watch page names the site's own streaming host; never hard-code one.
    let stream_base = props
        .get("scws_url")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| Url::parse(value).ok())
        .filter(|value| http::validate(value).is_ok());
    let episode = props.get("episode").and_then(|episode| {
        episode.is_object().then(|| StreamingCommunityEpisode {
            identifier: episode.get("id").and_then(query_value),
            name: episode
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            number: episode.get("number").and_then(serde_json::Value::as_u64),
            season: episode
                .get("season")
                .and_then(|season| season.get("number"))
                .and_then(serde_json::Value::as_u64),
        })
    });
    let title = props
        .get("title")
        .and_then(|title| title.get("name"))
        .and_then(serde_json::Value::as_str);
    let embed_url = props
        .get("embedUrl")
        .and_then(serde_json::Value::as_str)
        .ok_or(ResolveError::NoDownload)?;
    let mut embed = http::join(&watch, embed_url).ok_or(ResolveError::NoDownload)?;
    if let Some(episode) = &episode {
        // Series iframes select the episode; keep the parameters when present.
        if let Some(identifier) = episode.identifier.as_deref() {
            embed = with_query(&embed, "episode_id", identifier);
        }
        embed = with_query(&embed, "next_episode", "1");
    }
    let response = ctx.get(embed.clone()).send().await?;
    let iframe = response.url().clone();
    let body = http::body(response, http::PAGE_LIMIT).await?;
    let embed = first_iframe_src(&iframe, &body).ok_or(ResolveError::NoDownload)?;
    // The embed page requires the Referer of the page embedding it (plain HTTP
    // header, site requirement — not an anti-bot evasion; ADR-0016).
    let referer = HeaderValue::from_str(iframe.as_str()).map_err(|_| ResolveError::InvalidLink)?;
    let response = ctx
        .get(embed.clone())
        .header(header::REFERER, referer)
        .send()
        .await?;
    let body = http::body(response, http::PAGE_LIMIT).await?;
    // The embed carries the tokenised master playlist; the streams list is a
    // mirror whose URLs never work without the token parameters (never bare).
    let playlist = js_object(&body, "masterPlaylist").unwrap_or_default();
    let streams = js_array(&body, "streams").unwrap_or_default();
    let usable = |stream: &&serde_json::Value| {
        stream
            .get("url")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|url| !url.is_empty())
    };
    let mirror = streams
        .iter()
        .find(|stream| {
            stream.get("active").and_then(serde_json::Value::as_bool) == Some(true)
                && usable(stream)
        })
        .or_else(|| streams.iter().find(usable))
        .cloned();
    let source = if playlist
        .get("url")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|url| !url.is_empty())
    {
        &playlist
    } else {
        tracing::debug!(
            "StreamingCommunity master playlist unavailable; trying the streams mirror"
        );
        mirror.as_ref().ok_or(ResolveError::NoDownload)?
    };
    let stream = source
        .get("url")
        .and_then(serde_json::Value::as_str)
        .ok_or(ResolveError::NoDownload)?;
    let mut master = http::join(stream_base.as_ref().unwrap_or(&embed), stream)
        .ok_or(ResolveError::NoDownload)?;
    // Mirror parameters first; the master playlist's win on clashes.
    let mut params: Vec<(String, String)> = Vec::new();
    if let Some(entry) = mirror.as_ref() {
        playlist_params(entry, &mut params);
    }
    playlist_params(&playlist, &mut params);
    for (key, value) in &params {
        master = with_query(&master, key, value);
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::REFERER,
        HeaderValue::from_str(embed.as_str()).map_err(|_| ResolveError::InvalidLink)?,
    );
    Ok(Resolution {
        url: master,
        headers,
        limits: HosterLimits::default(),
        // Token expiry of the selected source: the master playlist on the
        // happy path, the mirror entry when falling back to it.
        expires: playlist_expires(source),
        filename: streaming_community_filename(title, episode.as_ref()),
        manifest: Some(ManifestKind::Hls),
    })
}

/// Mirrors the resolver's generic HTML behaviour for pages that only look
/// like StreamingCommunity watch pages (decision 6, ADR-0016).
async fn generic_html_fallback(
    ctx: &Context,
    base: &Url,
    body: &str,
) -> Result<Resolution, ResolveError> {
    match resolve_generic_html(ctx, base, body).await? {
        Some(url) => Ok(ctx.direct(url, base, HosterLimits::default())),
        None => Err(ResolveError::NoDownload),
    }
}

fn query_value(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(value) => Some(value.clone()),
        serde_json::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

/// Appends the token parameters carried by a masterPlaylist-shaped object:
/// its `params` object plus `token`, `expires` and a non-empty `asn`.
fn playlist_params(source: &serde_json::Value, params: &mut Vec<(String, String)>) {
    if let Some(values) = source.get("params").and_then(serde_json::Value::as_object) {
        params.extend(
            values
                .iter()
                .filter_map(|(key, value)| query_value(value).map(|value| (key.clone(), value)))
                .filter(|(_, value)| !value.is_empty()),
        );
    }
    if let Some(token) = source
        .get("token")
        .and_then(serde_json::Value::as_str)
        .filter(|token| !token.is_empty())
    {
        params.push(("token".to_owned(), token.to_owned()));
    }
    if let Some(expires) = expires_seconds(source) {
        params.push(("expires".to_owned(), expires.to_string()));
    }
    if let Some(asn) = source
        .get("asn")
        .and_then(serde_json::Value::as_str)
        .filter(|asn| !asn.is_empty())
    {
        params.push(("asn".to_owned(), asn.to_owned()));
    }
}

/// Token expiry carried either at the top level or, like the live pages,
/// inside the `params` object as a string or numeric epoch timestamp.
fn playlist_expires(source: &serde_json::Value) -> Option<SystemTime> {
    let seconds = expires_seconds(source)?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
}

/// Epoch seconds of the source's `expires`, accepting either a JSON number or
/// a numeric string at the top level or in its nested `params` object.
fn expires_seconds(source: &serde_json::Value) -> Option<u64> {
    let value = source.get("expires").or_else(|| {
        source
            .get("params")
            .and_then(|params| params.get("expires"))
    })?;
    match value {
        serde_json::Value::String(value) => value.parse::<u64>().ok(),
        value => value.as_u64(),
    }
    .filter(|seconds| *seconds > 0)
}

/// Extracts the JavaScript object literal assigned to `window.<name>` (or
/// `<name>`) from an embed page and parses it as JSON. The embed pages mix
/// single-quoted strings with unquoted keys, so a direct JSON parse is not
/// possible (ADR-0016).
fn js_object(body: &str, name: &str) -> Option<serde_json::Value> {
    let literal = js_literal(js_assigned(body, name)?)?;
    let value: serde_json::Value = serde_json::from_str(&js_to_json(literal)?).ok()?;
    value.is_object().then_some(value)
}

/// Extracts the JavaScript array literal assigned to `window.<name>` (or
/// `<name>`) from an embed page and parses it as a JSON array.
fn js_array(body: &str, name: &str) -> Option<Vec<serde_json::Value>> {
    let literal = js_literal(js_assigned(body, name)?)?;
    let value: serde_json::Value = serde_json::from_str(&js_to_json(literal)?).ok()?;
    serde_json::Value::as_array(&value).map(|values| values.to_vec())
}

/// Returns the JavaScript source assigned to `window.<name>` or `<name>`: the
/// text right of the assignment's `=`, trimmed. Occurrences that are part of a
/// longer identifier or not an assignment are skipped.
fn js_assigned<'a>(body: &'a str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(offset) = body[from..].find(name) {
        let start = from + offset;
        from = start + name.len();
        let identifier = |byte: Option<&u8>| {
            byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'$')
        };
        if identifier(body.as_bytes()[..start].last())
            || identifier(body.as_bytes()[from..].first())
        {
            continue;
        }
        let assignment = body[from..].trim_start();
        if let Some(value) = assignment
            .strip_prefix('=')
            .filter(|value| !value.starts_with(['=', '>']))
            .map(str::trim_start)
        {
            return Some(value);
        }
    }
    None
}

/// Returns the object/array literal starting at the first `{` or `[` of
/// `value`, skipping string contents so nested brackets cannot truncate it.
fn js_literal(value: &str) -> Option<&str> {
    let bytes = value.as_bytes();
    let start = bytes.iter().position(|byte| matches!(byte, b'{' | b'['))?;
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(_) if byte == b'\\' => index += 1,
            Some(active) if byte == active => quote = None,
            None if matches!(byte, b'\'' | b'"' | b'`') => quote = Some(byte),
            None if matches!(byte, b'{' | b'[') => depth += 1,
            None if byte == b'}' || byte == b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&value[..=index]);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Converts a JavaScript object/array literal into JSON: quotes bare keys,
/// rewrites single-quoted strings and drops trailing commas. Returns `None`
/// when the literal cannot be salvaged.
fn js_to_json(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\'' || byte == b'"' {
            let (content, next) = js_quoted(source, index)?;
            out.push('"');
            out.push_str(&content);
            out.push('"');
            index = next;
        } else if byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$' {
            let end = source[index..]
                .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'))
                .map_or(source.len(), |offset| index + offset);
            let word = &source[index..end];
            let after = source[end..].trim_start();
            if after.starts_with(':') {
                out.push('"');
                out.push_str(word);
                out.push_str("\":");
                index = end + source[end..].len() - after.len() + 1;
            } else {
                // Bare value: keep JSON primitives, neutralise the rest.
                out.push_str(match word {
                    "true" | "false" | "null" => word,
                    _ => "null",
                });
                index = end;
            }
        } else if byte == b',' {
            if !source[index + 1..].trim_start().starts_with(['}', ']']) {
                out.push(',');
            }
            index += 1;
        } else {
            let ch = source[index..].chars().next()?;
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    Some(out)
}

/// Converts the JavaScript string literal starting at `start` into its
/// JSON-safe inner content; returns the content and the index just past the
/// closing quote.
fn js_quoted(source: &str, start: usize) -> Option<(String, usize)> {
    let bytes = source.as_bytes();
    let quote = *bytes.get(start)?;
    let mut out = String::new();
    let mut index = start + 1;
    loop {
        let byte = *bytes.get(index)?;
        if byte == b'\\' {
            let escaped = source.get(index + 1..)?.chars().next()?;
            match escaped {
                // Escapes already valid in JSON pass through unchanged.
                '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' => {
                    out.push('\\');
                    out.push(escaped);
                    index += 2;
                }
                'u' => {
                    out.push_str(source.get(index..index + 6)?);
                    index += 6;
                }
                // JavaScript drops the backslash of any other escape.
                escaped => {
                    out.push(escaped);
                    index += 1 + escaped.len_utf8();
                }
            }
            continue;
        }
        if byte == quote {
            return Some((out, index + 1));
        }
        let ch = source[index..].chars().next()?;
        if (ch as u32) < 0x20 {
            out.push_str(&format!("\\u{:04x}", ch as u32));
        } else {
            out.push(ch);
        }
        index += ch.len_utf8();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct IndexCrawler;

impl CrawlerPlugin for IndexCrawler {
    fn matches(&self, url: &Url) -> bool {
        http::validate(url).is_ok()
    }
    fn crawl<'a>(&'a self, ctx: &'a Context, url: &'a Url) -> ResolveFuture<'a, PageAnalysis> {
        Box::pin(async move {
            if Builtin::GitHubReleases.matches(url)
                && let Some(endpoint) = github_release_endpoint(url)
            {
                match github_release_assets(ctx, url, endpoint).await {
                    Ok(analysis) => return Ok(analysis),
                    Err(ResolveError::Cancelled) => return Err(ResolveError::Cancelled),
                    Err(error) => {
                        tracing::debug!(%error, "Could not load structured GitHub release assets")
                    }
                }
            }
            let response = ctx.get(url.clone()).send().await?;
            if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                return Ok(PageAnalysis::direct(url.clone(), Some(0)));
            }
            if !http::is_html(&response) {
                http::status(&response)?;
                return Ok(PageAnalysis::from_response(url.clone(), &response));
            }
            let base = response.url().clone();
            let body = http::page(response).await?;
            if let Ok((XfsStep::Form(_), _)) = xfs_step(&base, &body) {
                return Ok(PageAnalysis::hoster(
                    url.clone(),
                    Builtin::XFileSharing.name(),
                ));
            }
            let mut analysis = ctx.analyze_page(&base, &body, &[]).await;
            grabber::probe(ctx, &base, &mut analysis).await;
            Ok(analysis)
        })
    }
}

fn github_release_endpoint(url: &Url) -> Option<Url> {
    let mut path = url.path_segments()?;
    let (owner, repository) = (path.next()?, path.next()?);
    if path.next()? != "releases" {
        return None;
    }
    let mut endpoint = Url::parse("https://api.github.com").ok()?;
    {
        let mut output = endpoint.path_segments_mut().ok()?;
        output.extend(["repos", owner, repository, "releases"]);
        match path.next()? {
            "latest" if path.next().is_none() => {
                output.push("latest");
            }
            "tag" => {
                let encoded_tag = path.collect::<Vec<_>>().join("/");
                let tag = percent_encoding::percent_decode_str(&encoded_tag)
                    .decode_utf8()
                    .ok()?;
                if tag.is_empty() {
                    return None;
                }
                output.extend(["tags", tag.as_ref()]);
            }
            _ => return None,
        }
    }
    Some(endpoint)
}

async fn github_release_assets(
    ctx: &Context,
    source: &Url,
    endpoint: Url,
) -> Result<PageAnalysis, ResolveError> {
    #[derive(serde::Deserialize)]
    struct Asset {
        name: String,
        size: u64,
        browser_download_url: String,
    }
    #[derive(serde::Deserialize)]
    struct Release {
        name: Option<String>,
        tag_name: String,
        assets: Vec<Asset>,
    }

    let response = ctx
        .get(endpoint)
        .header(header::ACCEPT, "application/vnd.github+json")
        .send()
        .await?;
    let body = http::body(response, http::PAGE_LIMIT).await?;
    let release: Release = serde_json::from_str(&body).map_err(|_| ResolveError::NoDownload)?;
    let repository = source
        .path()
        .split_once("/releases/")
        .ok_or(ResolveError::NoDownload)?
        .0;
    let prefix = format!("{repository}/releases/download/");
    let candidates = release
        .assets
        .into_iter()
        .filter_map(|asset| {
            let url = http::join(source, &asset.browser_download_url)?;
            let path = url.path();
            (url.origin() == source.origin()
                && path
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(&prefix)))
            .then(|| grabber::hoster_candidate(url, Some(&asset.name), Some(asset.size)))
        })
        .collect();
    Ok(PageAnalysis::Page {
        title: release
            .name
            .filter(|name| !name.is_empty())
            .unwrap_or(release.tag_name),
        candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HosterCredentials, Resolver};
    use ruscello_testkit::{FileSpec, Reply, TestServer};
    use std::sync::{Arc, Mutex};
    use tokio_util::sync::CancellationToken;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn recognizes_release_tags_and_reads_asset_names_and_sizes() -> TestResult {
        let source = Url::parse("https://github.com/owner/project/releases/tag/release/v1")?;
        assert_eq!(
            github_release_endpoint(&source)
                .ok_or("missing endpoint")?
                .as_str(),
            "https://api.github.com/repos/owner/project/releases/tags/release%2Fv1"
        );
        let direct = Url::parse(
            "https://github.com/owner/project/releases/download/release/v1/installer.exe",
        )?;
        assert!(github_release_endpoint(&direct).is_none());
        let server = TestServer::start().await?;
        let response_url = server.route("/release", |_| Reply::bytes("application/json", br#"{
          "name":"Release One", "tag_name":"release/v1", "assets":[
            {"name":"setup.exe","size":1048576,"browser_download_url":"https://github.com/owner/project/releases/download/release/v1/installer.exe"},
            {"name":"unrelated.exe","size":3,"browser_download_url":"https://github.com/other/project/issue-1"}
          ]
        }"#.to_vec()));
        let cancel = CancellationToken::new();
        let resolver = Resolver::new(None)?;
        let analysis = github_release_assets(
            &resolver.context(&cancel),
            &source,
            Url::parse(&response_url)?,
        )
        .await?;
        let PageAnalysis::Page { title, candidates } = analysis else {
            panic!("expected asset collection")
        };
        assert_eq!(title, "Release One");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].url, direct);
        assert_eq!(candidates[0].filename, "setup.exe");
        assert_eq!(candidates[0].size, Some(1048576));
        Ok(())
    }

    #[tokio::test]
    async fn parses_fuckingfast_html_and_refuses_verification() -> TestResult {
        let server = TestServer::start().await?;
        let url = Url::parse(&server.route("/share", |_| {
            Reply::html(include_str!(
                "../tests/fixtures/fuckingfast-2026-11-14.html"
            ))
        }))?;
        let blocked = Url::parse(&server.route("/challenge", |_| {
            Reply::html(include_str!("../tests/fixtures/challenge-2026-11-14.html"))
        }))?;
        let resolver = Resolver::new(None)?;
        let ctx = resolver.context(&CancellationToken::new());
        let result = Builtin::FuckingFast.resolve(&ctx, &url).await?;
        assert_eq!(result.url.path(), "/dl/fixture-token");
        assert_eq!(result.limits, HosterLimits::default());
        assert!(matches!(
            Builtin::FuckingFast.resolve(&ctx, &blocked).await,
            Err(ResolveError::VerificationRequired)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn resolves_fuckingfast_hx_post_and_ignores_passive_cf_beacon() -> TestResult {
        let server = TestServer::start().await?;
        let go_url = server.route("/f/item/go", |req| {
            assert_eq!(req.method, ruscello_testkit::Method::POST);
            assert_eq!(
                req.headers
                    .get("hx-request")
                    .and_then(|value| value.to_str().ok()),
                Some("true")
            );
            let mut headers = ruscello_testkit::HeaderMap::new();
            headers.insert(
                "hx-redirect",
                ruscello_testkit::HeaderValue::from_static("/dl/hx-token"),
            );
            Reply::Response(ruscello_testkit::StatusCode::OK, headers, String::new())
        });
        assert!(go_url.ends_with("/f/item/go"));
        let share_url = Url::parse(&server.route("/item", |_| {
            Reply::html(
                r#"<html><body>
                <a class="link-button" hx-post="/f/item/go" hx-swap="none">DOWNLOAD</a>
                <script src="/cdn-cgi/challenge-platform/scripts/jsd/main.js"></script>
                </body></html>"#,
            )
        }))?;
        let active_cf = Url::parse(&server.route("/cf-active", |_| {
            Reply::html(
                r#"<html><script>window._cf_chl_opt = {};</script>
                <script src="/cdn-cgi/challenge-platform/orchestrate/chl_page/v1"></script>
                </html>"#,
            )
        }))?;

        let resolver = Resolver::new(None)?;
        let ctx = resolver.context(&CancellationToken::new());
        let resolved = Builtin::FuckingFast.resolve(&ctx, &share_url).await?;
        assert_eq!(resolved.url.path(), "/dl/hx-token");
        assert_eq!(resolved.limits, HosterLimits::default());
        assert!(matches!(
            Builtin::FuckingFast.resolve(&ctx, &active_cf).await,
            Err(ResolveError::VerificationRequired)
        ));
        let dl_url = Url::parse("https://dl.fuckingfast.co/dl/abc")?;
        let page_url = Url::parse("https://fuckingfast.co/item")?;
        assert!(Builtin::FuckingFast.matches(&dl_url));
        assert!(is_fuckingfast_dl(&page_url, &dl_url));
        Ok(())
    }

    #[tokio::test]
    async fn xfs_download_countdown_with_captcha_requests_verification() -> TestResult {
        let server = TestServer::start().await?;
        let url = Url::parse(&server.route("/xfs-turnstile", |req| match req.method {
            ruscello_testkit::Method::GET => Reply::html(
                r#"<form method="post" action="/xfs-turnstile">
                    <input type="hidden" name="op" value="download1">
                    <input type="hidden" name="id" value="abc123">
                </form>"#,
            ),
            ruscello_testkit::Method::POST => Reply::html(
                r#"<download-countdown :countdown="5" :has-captcha="true"
                    captcha-html="<div class='cf-turnstile'></div>"></download-countdown>"#,
            ),
            _ => Reply::status(ruscello_testkit::StatusCode::METHOD_NOT_ALLOWED),
        }))?;

        let resolver = Resolver::new(None)?;
        let ctx = resolver.context(&CancellationToken::new());
        assert!(matches!(
            Builtin::XFileSharing.resolve(&ctx, &url).await,
            Err(ResolveError::VerificationRequired)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn xfs_submits_free_forms_after_countdown() -> TestResult {
        let server = TestServer::start().await?;
        let file = server.file(FileSpec::random(7, 42));
        let submitted = Arc::new(Mutex::new(None::<tokio::time::Instant>));
        let url = Url::parse(&server.route("/xfs", move |request| {
            let form = String::from_utf8_lossy(&request.body);
            if request.method == ruscello_testkit::Method::GET {
                Reply::html(include_str!("../tests/fixtures/xfs-free-2026-11-14.html"))
            } else if form.contains("op=download1") && form.contains("method_free=Free+Download") {
                *submitted
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(tokio::time::Instant::now());
                Reply::html(include_str!(
                    "../tests/fixtures/xfs-countdown-2026-11-14.html"
                ))
            } else if form.contains("op=download2")
                && form.contains("download=yes")
                && submitted
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some_and(|time| time.elapsed() >= Duration::from_secs(1))
            {
                let mut headers = reqwest::header::HeaderMap::new();
                if let Ok(location) = HeaderValue::from_str(file.url()) {
                    headers.insert(header::LOCATION, location);
                }
                Reply::Response(StatusCode::SEE_OTHER, headers, String::new())
            } else {
                Reply::status(StatusCode::FORBIDDEN)
            }
        }))?;
        assert!(
            Builtin::XFileSharing
                .matches(&Url::parse("https://datanodes.to/abcdefghijkl/file.zip")?)
        );
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let result = Builtin::XFileSharing.resolve(&ctx, &url).await?;
        assert!(result.url.path().ends_with("payload.bin"));
        Ok(())
    }

    #[derive(Debug)]
    struct FixtureCredentials;

    impl crate::AccountStore for FixtureCredentials {
        fn get(&self, _host: String) -> ResolveFuture<'_, Option<HosterCredentials>> {
            Box::pin(std::future::ready(Ok(Some(HosterCredentials {
                username: String::new(),
                password: "fixture-token".into(),
            }))))
        }
    }

    #[tokio::test]
    async fn public_url_plugins_select_download_endpoints() -> TestResult {
        let ctx = Resolver::new(None)?
            .with_accounts(FixtureCredentials)
            .context(&CancellationToken::new());
        for (plugin, original, expected) in [
            (
                Builtin::Pixeldrain,
                "https://pixeldrain.com/u/Fixture1",
                "https://pixeldrain.com/api/file/Fixture1?download",
            ),
            (
                Builtin::Dropbox,
                "https://www.dropbox.com/scl/fi/demo/file.pdf?rlkey=demo&dl=0",
                "https://www.dropbox.com/scl/fi/demo/file.pdf?rlkey=demo&dl=1",
            ),
            (
                Builtin::OneDrive,
                "https://onedrive.live.com/?id=demo&download=0",
                "https://onedrive.live.com/?id=demo&download=1",
            ),
            (
                Builtin::GitHubReleases,
                "https://github.com/team/example/releases/download/v1/example.zip",
                "https://github.com/team/example/releases/download/v1/example.zip",
            ),
            (
                Builtin::SourceForge,
                "https://sourceforge.net/projects/demo/files/v1/demo.zip/download",
                "https://downloads.sourceforge.net/project/demo/v1/demo.zip",
            ),
            (
                Builtin::InternetArchive,
                "https://archive.org/download/demo/demo.iso",
                "https://archive.org/download/demo/demo.iso",
            ),
        ] {
            let original = Url::parse(original)?;
            assert!(plugin.matches(&original));
            let resolved = plugin.resolve(&ctx, &original).await?;
            assert_eq!(resolved.url.as_str(), expected);
            if plugin == Builtin::Pixeldrain {
                assert!(
                    resolved
                        .headers
                        .get(header::AUTHORIZATION)
                        .is_some_and(HeaderValue::is_sensitive)
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn extracts_mediafire_gofile_and_drive_confirmation() -> TestResult {
        let server = TestServer::start().await?;
        let url = Url::parse(&server.route("/mediafire", |_| {
            Reply::html(include_str!("../tests/fixtures/mediafire-2026-11-14.html"))
        }))?;
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let result = Builtin::MediaFire.resolve(&ctx, &url).await?;
        assert_eq!(result.url.host_str(), Some("download123.mediafire.com"));
        let result = gofile_link(
            &ctx,
            &Url::parse("https://gofile.io/d/fixture")?,
            include_str!("../tests/fixtures/gofile-2026-11-14.json"),
        )?;
        assert_eq!(result.filename.as_deref(), Some("Example.zip"));
        assert_eq!(result.url.host_str(), Some("store1.gofile.io"));
        let drive =
            Url::parse("https://drive.google.com/file/d/fixture-id/view?resourcekey=fixture-key")?;
        assert_eq!(
            drive_url(&drive)?.as_str(),
            "https://drive.usercontent.google.com/download?id=fixture-id&export=download&resourcekey=fixture-key"
        );
        let url = Url::parse(&server.route("/download", |request| {
            if request.uri.query().is_some_and(|query| {
                query.contains("confirm=fixture-confirm") && query.contains("uuid=fixture-uuid")
            }) {
                Reply::status(StatusCode::NO_CONTENT)
            } else {
                Reply::status(StatusCode::BAD_REQUEST)
            }
        }))?;
        let form = drive_form(
            &url,
            include_str!("../tests/fixtures/drive-confirm-2026-11-14.html"),
        )?;
        assert_eq!(
            form.send(&ctx, &url).await?.status(),
            StatusCode::NO_CONTENT
        );
        Ok(())
    }

    #[tokio::test]
    async fn linkgrabber_crawls_release_assets_and_probes_direct_files() -> TestResult {
        let server = TestServer::start().await?;
        let file = server.file(FileSpec::random(7, 42).filename("test.zip"));
        let page = Url::parse(&server.route("/project", |_| {
            Reply::html(include_str!(
                "../tests/fixtures/collections-2026-11-14.html"
            ))
        }))?;
        let resolver = Resolver::new(None)?;
        let token = CancellationToken::new();
        assert!(
            matches!(resolver.inspect(&Url::parse(file.url())?, &token).await?, PageAnalysis::Direct(candidate) if candidate.size == Some(42))
        );
        assert!(
            matches!(resolver.inspect(&page, &token).await?, PageAnalysis::Page { candidates, .. } if candidates.len() == 4)
        );
        for (url, file) in [
            ("https://github.com/team/example/releases", "example-v1.zip"),
            ("https://archive.org/details/example", "example.iso"),
        ] {
            let base = Url::parse(url)?;
            assert!(
                matches!(grabber::analyze_html(&base, include_str!("../tests/fixtures/collections-2026-11-14.html"), &[]),
                PageAnalysis::Page { candidates, .. } if candidates.iter().any(|candidate| candidate.filename == file))
            );
        }
        Ok(())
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

    /// Builds a watch page whose escaped `data-page` payload mirrors the
    /// StreamingCommunity shape verified on the live site. `origin` is the
    /// `scws_url` the plugin must honour instead of hard-coding a domain.
    fn watch_page(
        origin: Option<&str>,
        embed_url: &str,
        title: &str,
        episode: Option<serde_json::Value>,
    ) -> String {
        let mut props = serde_json::Map::new();
        props.insert("embedUrl".to_owned(), serde_json::json!(embed_url));
        if let Some(origin) = origin {
            props.insert("scws_url".to_owned(), serde_json::json!(origin));
        }
        props.insert("title".to_owned(), serde_json::json!({ "name": title }));
        if let Some(episode) = episode {
            props.insert("episode".to_owned(), episode);
        }
        // The live pages nest the payload under a top-level `props` key.
        let payload = serde_json::json!({ "props": props });
        let escaped = html_attr(&payload);
        format!("<html><body><div id=\"app\" data-page=\"{escaped}\"></div></body></html>")
    }

    #[test]
    fn streaming_community_matches_watch_paths_only() -> TestResult {
        for url in [
            "https://streamingcommunity.example/watch/123",
            "https://streamingcommunity.example/it/watch/123",
            "https://streamingcommunity.example/en/watch/98765/",
            "https://other-mirror.example/watch/1/",
        ] {
            assert!(
                Builtin::StreamingCommunity.matches(&Url::parse(url)?),
                "{url} should match"
            );
        }
        for url in [
            "https://www.youtube.com/watch?v=abc",
            "https://example.com/watch",
            "https://example.com/watch/abc",
            "https://example.com/watching/123",
            "https://example.com/embed/123",
            "https://example.com/movie/it/watch/123",
            "https://example.com/watch/123/extra",
            "https://example.com/",
        ] {
            assert!(
                !Builtin::StreamingCommunity.matches(&Url::parse(url)?),
                "{url} should not match"
            );
        }
        Ok(())
    }

    #[test]
    fn streaming_community_matches_season_paths_only() -> TestResult {
        let resolver = Resolver::new(None)?;
        for url in [
            "https://mirror.example/titles/123-my-show/season-2",
            "https://other-mirror.example/it/titles/123-my-show/season-2/",
            "https://mirror.example/en/titles/123-my-show/season-10/?from=test",
        ] {
            assert!(resolver.is_season_url(&Url::parse(url)?), "{url}");
        }
        for url in [
            "https://mirror.example/watch/123",
            "https://mirror.example/it/watch/123",
            "https://mirror.example/titles/123-/season-2",
            "https://mirror.example/titles/abc-my-show/season-2",
            "https://mirror.example/titles/123-my-show/season-",
            "https://mirror.example/titles/123-my-show/other-2",
            "https://mirror.example/titles/123-my-show/season-2/extra",
            "https://mirror.example/titles/123-my-show/season-2//",
            "https://mirror.example/file/123",
            "ftp://mirror.example/titles/123-my-show/season-2",
        ] {
            assert!(!resolver.is_season_url(&Url::parse(url)?), "{url}");
        }
        Ok(())
    }

    #[test]
    fn season_payload_filters_deduplicates_and_builds_watch_urls() -> TestResult {
        let target = streaming_community_season_target(&Url::parse(
            "https://source.example/titles/123-my-show/season-2",
        )?)
        .ok_or("missing season target")?;
        let final_url = Url::parse("https://final.example/it/titles/123-my-show/season-2/")?;
        let payload = serde_json::json!({
            "props": {
                "title": { "name": "My Show" },
                "loadedSeason": {
                    "number": 2,
                    "episodes": [
                        { "id": 101, "number": 1, "name": "" },
                        { "id": 101, "number": 1, "name": "Pilot", "duration": 42 },
                        { "id": 101, "number": 1, "name": "Duplicate", "duration": 42 },
                        { "number": 2, "name": "Missing ID" },
                        { "id": 102, "number": 2, "name": "" },
                        { "id": "103", "number": "2", "name": "Second", "duration": "43" },
                        { "id": 104, "name": "Unnumbered" }
                    ]
                }
            }
        });
        let body = format!(
            "<html><body><div data-page=\"{}\"></div></body></html>",
            html_attr(&payload)
        );
        let season =
            parse_streaming_community_season(&body, &final_url, &target).ok_or("missing season")?;
        assert_eq!(season.title, "My Show");
        assert_eq!(season.number, 2);
        assert_eq!(season.episodes.len(), 3);
        let first = &season.episodes[0];
        assert_eq!(first.id, "101");
        assert_eq!(first.number, Some(1));
        assert_eq!(first.name, "Pilot");
        assert_eq!(first.duration_secs, Some(42 * 60));
        assert_eq!(first.filename, "My Show S02E01 Pilot");
        let watch = Url::parse(&first.watch_url)?;
        assert_eq!(
            watch.origin().ascii_serialization(),
            final_url.origin().ascii_serialization()
        );
        assert_eq!(watch.path(), "/it/watch/123");
        assert_eq!(watch.query(), Some("e=101"));
        assert_eq!(season.episodes[1].id, "103");
        assert_eq!(season.episodes[1].duration_secs, Some(43 * 60));
        assert_eq!(season.episodes[2].filename, "My Show Unnumbered");
        let encoded = serde_json::to_string(&season)?;
        let decoded: Season = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, season);
        Ok(())
    }

    #[tokio::test]
    async fn season_inspection_does_not_resolve_episode_watch_pages() -> TestResult {
        let server = TestServer::start().await?;
        let payload = serde_json::json!({
            "props": {
                "title": { "name": "Local Show" },
                "loadedSeason": {
                    "number": 1,
                    "episodes": [
                        { "id": 201, "number": 1, "name": "One", "duration": 10 },
                        { "id": 202, "number": 2, "name": "Two", "duration": 11 }
                    ]
                }
            }
        });
        let body = format!(
            "<html><body><div data-page=\"{}\"></div></body></html>",
            html_attr(&payload)
        );
        let _season = server.route("/it/titles/123-local-show/season-1/", move |_| {
            Reply::html(body.clone())
        });
        let watch_hits = Arc::new(Mutex::new(0_u32));
        let _watch = {
            let hits = Arc::clone(&watch_hits);
            server.route("/it/watch/123", move |_| {
                *locked(&hits) += 1;
                Reply::status(StatusCode::OK)
            })
        };
        let resolver = Resolver::new(None)?;
        let season = resolver
            .inspect_season(&Url::parse(&_season)?, &CancellationToken::new())
            .await?
            .ok_or("missing inspected season")?;
        assert_eq!(season.episodes.len(), 2);
        assert_eq!(*locked(&watch_hits), 0);
        assert!(
            resolver
                .inspect_season(
                    &Url::parse("https://mirror.example/watch/123")?,
                    &CancellationToken::new(),
                )
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn season_inspection_reports_empty_and_verification_pages() -> TestResult {
        let server = TestServer::start().await?;
        let empty = serde_json::json!({
            "props": {
                "title": { "name": "Empty Show" },
                "loadedSeason": { "number": 1, "episodes": [] }
            }
        });
        let empty_body = format!(
            "<html><body><div data-page=\"{}\"></div></body></html>",
            html_attr(&empty)
        );
        let _empty = server.route("/titles/123-empty-show/season-1/", move |_| {
            Reply::html(empty_body.clone())
        });
        let _challenge = server.route("/it/titles/123-challenge-show/season-1/", |_| {
            Reply::html(
                "<html><body><script>window._cf_chl_opt = {};</script></body></html>".to_owned(),
            )
        });
        let resolver = Resolver::new(None)?;
        assert!(matches!(
            resolver
                .inspect_season(&Url::parse(&_empty)?, &CancellationToken::new(),)
                .await,
            Err(ResolveError::NoDownload)
        ));
        assert!(matches!(
            resolver
                .inspect_season(&Url::parse(&_challenge)?, &CancellationToken::new(),)
                .await,
            Err(ResolveError::VerificationRequired)
        ));
        Ok(())
    }

    #[test]
    fn streaming_community_filename_formats() {
        let episode = |name: Option<&str>, number: Option<u64>, season: Option<u64>| {
            StreamingCommunityEpisode {
                identifier: None,
                name: name.map(str::to_owned),
                number,
                season,
            }
        };
        // Movies keep the plain title; no title at all yields no filename.
        assert_eq!(
            streaming_community_filename(Some("Test Movie"), None).as_deref(),
            Some("Test Movie")
        );
        assert_eq!(streaming_community_filename(None, None), None);
        assert_eq!(streaming_community_filename(Some("   "), None), None);
        // Series: space-separated SxxEyy, episode name appended when present.
        assert_eq!(
            streaming_community_filename(
                Some("Series Show"),
                Some(&episode(Some("Pilot Episode"), Some(3), Some(2)))
            )
            .as_deref(),
            Some("Series Show S02E03 Pilot Episode")
        );
        assert_eq!(
            streaming_community_filename(
                Some("Series Show"),
                Some(&episode(None, Some(3), Some(2)))
            )
            .as_deref(),
            Some("Series Show S02E03")
        );
        assert_eq!(
            streaming_community_filename(
                Some("Series Show"),
                Some(&episode(Some("   "), Some(3), Some(2)))
            )
            .as_deref(),
            Some("Series Show S02E03")
        );
        // Missing season or number keeps the title plus the episode name.
        assert_eq!(
            streaming_community_filename(
                Some("Series Show"),
                Some(&episode(Some("Pilot"), None, Some(2)))
            )
            .as_deref(),
            Some("Series Show Pilot")
        );
        assert_eq!(
            streaming_community_filename(
                Some("Series Show"),
                Some(&episode(Some("Pilot"), Some(3), None))
            )
            .as_deref(),
            Some("Series Show Pilot")
        );
        assert_eq!(
            streaming_community_filename(Some("Series Show"), Some(&episode(None, Some(3), None)))
                .as_deref(),
            Some("Series Show")
        );
        assert_eq!(
            streaming_community_filename(None, Some(&episode(Some("Pilot"), None, None)))
                .as_deref(),
            Some("Pilot")
        );
        // Whitespace is collapsed, never OS-sanitised here.
        assert_eq!(
            streaming_community_filename(Some("  Test   Movie\n"), None).as_deref(),
            Some("Test Movie")
        );
        // No title but an episode present: the SxxEyy part stands alone.
        assert_eq!(
            streaming_community_filename(None, Some(&episode(Some("Pilot"), Some(3), Some(2))))
                .as_deref(),
            Some("S02E03 Pilot")
        );
    }

    #[tokio::test]
    async fn streaming_community_resolves_movie_master_playlist() -> TestResult {
        let server = TestServer::start().await?;
        let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
        let origin = Url::parse(&probe)?.origin().ascii_serialization();
        // The embed page rejects requests without a Referer, mirroring the
        // real site; the plugin must send the iframe URL as the Referer.
        let referer_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let embed = {
            let seen = Arc::clone(&referer_seen);
            server.route("/embed/xyz", move |request| {
                let referer = request
                    .headers
                    .get(header::REFERER)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                *locked(&seen) = referer.clone();
                match referer {
                    Some(_) => Reply::html(
                        "<html><body><script>\n\
                         window.streams = [ { name: 'Server1', active: false, url: 'https://ignored.invalid/playlist/900?cf=1' }, { name: 'Server2', active: true, url: 'https://ignored.invalid/playlist/900?cf=0' } ];\n\
                         window.masterPlaylist = {\n\
                             params: { 'token': 'tok-1', 'expires': '1900000000', 'asn': '', 'cf': '1' },\n\
                             url: '/playlist/900',\n\
                         };\n\
                         </script></body></html>",
                    ),
                    None => Reply::status(StatusCode::FORBIDDEN),
                }
            })
        };
        let _iframe = server.route("/it/iframe/abc", move |_| {
            Reply::html(format!(
                "<html><body><iframe src=\"{embed}\"></iframe></body></html>"
            ))
        });
        let watch = server.route("/it/watch/123", {
            let origin = origin.clone();
            move |_| {
                Reply::html(watch_page(
                    Some(origin.as_str()),
                    "/it/iframe/abc",
                    "Test Movie",
                    None,
                ))
            }
        });
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let result = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&watch)?)
            .await?;
        // The masterPlaylist URL wins over the streams mirror URL and joins
        // against the page-provided scws_url — never a hard-coded domain.
        assert_eq!(result.url.origin().ascii_serialization(), origin);
        assert_eq!(result.url.path(), "/playlist/900");
        let query = query_map(result.url.query().unwrap_or_default());
        // The embedded params (strings, as on the live site) are appended;
        // an empty asn is skipped.
        assert_eq!(query.get("token").map(String::as_str), Some("tok-1"));
        assert_eq!(query.get("expires").map(String::as_str), Some("1900000000"));
        assert!(!query.contains_key("asn"), "{query:?}");
        assert_eq!(query.get("cf").map(String::as_str), Some("1"));
        assert_eq!(result.manifest, Some(ManifestKind::Hls));
        assert_eq!(
            result.expires,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_900_000_000))
        );
        assert_eq!(result.filename.as_deref(), Some("Test Movie"));
        assert_eq!(result.limits, HosterLimits::default());
        // The final resolution carries the embed page as Referer ...
        assert_eq!(
            result
                .headers
                .get(header::REFERER)
                .and_then(|value| value.to_str().ok()),
            Some(format!("{origin}/embed/xyz").as_str())
        );
        // ... and the embed fetch itself carried the iframe page as Referer.
        assert_eq!(
            locked(&referer_seen).as_deref(),
            Some(format!("{origin}/it/iframe/abc").as_str())
        );
        Ok(())
    }

    #[tokio::test]
    async fn streaming_community_series_keeps_episode_params_and_names_file() -> TestResult {
        let server = TestServer::start().await?;
        let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
        let origin = Url::parse(&probe)?.origin().ascii_serialization();
        let _embed = server.route("/embed/series", |request| {
            if request.headers.contains_key(header::REFERER) {
                Reply::html(
                    "<html><body><script>\n\
                     window.masterPlaylist = { url: '/playlist/series', token: 's-tok', expires: 1900000001 };\n\
                     </script></body></html>",
                )
            } else {
                Reply::status(StatusCode::FORBIDDEN)
            }
        });
        let query_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let _iframe = {
            let seen = Arc::clone(&query_seen);
            server.route("/it/iframe/series", move |request| {
                *locked(&seen) = request.uri.query().map(str::to_owned);
                Reply::html("<html><body><iframe src=\"/embed/series\"></iframe></body></html>")
            })
        };
        let watch = server.route("/it/watch/777", {
            let origin = origin.clone();
            move |_| {
                Reply::html(watch_page(
                    Some(origin.as_str()),
                    "/it/iframe/series",
                    "Series Show",
                    Some(serde_json::json!({
                        "id": 61247,
                        "name": "Pilot Episode",
                        "number": 3,
                        "season": { "number": 2 }
                    })),
                ))
            }
        });
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let result = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&watch)?)
            .await?;
        assert_eq!(
            result.filename.as_deref(),
            Some("Series Show S02E03 Pilot Episode")
        );
        assert_eq!(result.url.origin().ascii_serialization(), origin);
        assert_eq!(result.url.path(), "/playlist/series");
        let query = query_map(result.url.query().unwrap_or_default());
        assert_eq!(query.get("token").map(String::as_str), Some("s-tok"));
        assert_eq!(query.get("expires").map(String::as_str), Some("1900000001"));
        assert_eq!(
            result.expires,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_900_000_001))
        );
        assert_eq!(result.manifest, Some(ManifestKind::Hls));
        // The series iframe URL keeps the episode selection parameters.
        let iframe_query = query_map(&locked(&query_seen).clone().unwrap_or_default());
        assert_eq!(
            iframe_query.get("episode_id").map(String::as_str),
            Some("61247")
        );
        assert_eq!(
            iframe_query.get("next_episode").map(String::as_str),
            Some("1")
        );
        Ok(())
    }

    #[tokio::test]
    async fn streaming_community_top_level_string_expires_is_forwarded() -> TestResult {
        let server = TestServer::start().await?;
        let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
        let origin = Url::parse(&probe)?.origin().ascii_serialization();
        let _embed = server.route("/embed/string-expires", |request| {
            if request.headers.contains_key(header::REFERER) {
                Reply::html(
                    "<html><body><script>\n\
                     window.masterPlaylist = { url: '/playlist/string-expires', token: 's-tok', expires: '1900000010' };\n\
                     </script></body></html>",
                )
            } else {
                Reply::status(StatusCode::FORBIDDEN)
            }
        });
        let _iframe = server.route("/it/iframe/string-expires", |_| {
            Reply::html("<html><body><iframe src=\"/embed/string-expires\"></iframe></body></html>")
        });
        let watch = server.route("/it/watch/778", {
            let origin = origin.clone();
            move |_| {
                Reply::html(watch_page(
                    Some(origin.as_str()),
                    "/it/iframe/string-expires",
                    "String Expiry Movie",
                    None,
                ))
            }
        });
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let result = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&watch)?)
            .await?;
        let query = query_map(result.url.query().unwrap_or_default());
        assert_eq!(query.get("expires").map(String::as_str), Some("1900000010"));
        assert_eq!(
            result.expires,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_900_000_010))
        );
        Ok(())
    }

    #[tokio::test]
    async fn streaming_community_without_master_playlist_uses_streams_mirror() -> TestResult {
        let server = TestServer::start().await?;
        let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
        let origin = Url::parse(&probe)?.origin().ascii_serialization();
        let _embed = server.route("/embed/fallback", |request| {
            if request.headers.contains_key(header::REFERER) {
                Reply::html(
                    "<html><body><script>\n\
                     window.streams = [ { name: 'Server1', active: false, url: '/playlist/inactive', token: 'skip-tok' }, { name: 'Server2', active: true, url: '/playlist/fb', token: 'fb-tok', expires: 1700000000, asn: '' } ];\n\
                     </script></body></html>",
                )
            } else {
                Reply::status(StatusCode::FORBIDDEN)
            }
        });
        let _iframe = server.route("/it/iframe/fallback", |_| {
            Reply::html("<html><body><iframe src=\"/embed/fallback\"></iframe></body></html>")
        });
        let watch = server.route("/it/watch/404", {
            let origin = origin.clone();
            move |_| {
                Reply::html(watch_page(
                    Some(origin.as_str()),
                    "/it/iframe/fallback",
                    "Fallback Movie",
                    None,
                ))
            }
        });
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let result = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&watch)?)
            .await?;
        assert_eq!(result.url.origin().ascii_serialization(), origin);
        assert_eq!(result.url.path(), "/playlist/fb");
        let query = query_map(result.url.query().unwrap_or_default());
        // The mirror URL never works bare: its token parameters are appended.
        assert_eq!(query.get("token").map(String::as_str), Some("fb-tok"));
        assert_eq!(query.get("expires").map(String::as_str), Some("1700000000"));
        // An empty asn is skipped instead of sent as an empty parameter.
        assert!(!query.contains_key("asn"), "{query:?}");
        // The expiry comes from the selected mirror entry.
        assert_eq!(
            result.expires,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        assert_eq!(result.manifest, Some(ManifestKind::Hls));
        assert_eq!(result.filename.as_deref(), Some("Fallback Movie"));
        Ok(())
    }

    #[tokio::test]
    async fn streaming_community_merge_fallback_params_mirror_first_playlist_wins() -> TestResult {
        let server = TestServer::start().await?;
        let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
        let origin = Url::parse(&probe)?.origin().ascii_serialization();
        let _embed = server.route("/embed/merge", |request| {
            if request.headers.contains_key(header::REFERER) {
                Reply::html(
                    "<html><body><script>\n\
                     window.masterPlaylist = { token: 'p-tok', expires: 1900000009, params: { shared: 'playlist', only_playlist: 'p' } };\n\
                     window.streams = [ { url: '/playlist/fb', token: 'm-tok', expires: 1700000000, asn: 'AS-M', params: { shared: 'mirror', only_mirror: 'm' } } ];\n\
                     </script></body></html>",
                )
            } else {
                Reply::status(StatusCode::FORBIDDEN)
            }
        });
        let _iframe = server.route("/it/iframe/merge", |_| {
            Reply::html("<html><body><iframe src=\"/embed/merge\"></iframe></body></html>")
        });
        let watch = server.route("/it/watch/321", {
            let origin = origin.clone();
            move |_| {
                Reply::html(watch_page(
                    Some(origin.as_str()),
                    "/it/iframe/merge",
                    "Merge Movie",
                    None,
                ))
            }
        });
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let result = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&watch)?)
            .await?;
        // The masterPlaylist carries no url: the streams mirror is selected.
        assert_eq!(result.url.origin().ascii_serialization(), origin);
        assert_eq!(result.url.path(), "/playlist/fb");
        let query = query_map(result.url.query().unwrap_or_default());
        // Mirror parameters merge first, the master playlist's win on clashes.
        assert_eq!(query.get("shared").map(String::as_str), Some("playlist"));
        assert_eq!(query.get("only_mirror").map(String::as_str), Some("m"));
        assert_eq!(query.get("only_playlist").map(String::as_str), Some("p"));
        assert_eq!(query.get("token").map(String::as_str), Some("p-tok"));
        assert_eq!(query.get("expires").map(String::as_str), Some("1900000009"));
        // The mirror-only asn survives the merge.
        assert_eq!(query.get("asn").map(String::as_str), Some("AS-M"));
        // The resolution expiry comes from the selected mirror entry, while the
        // query keeps the winning master playlist expires.
        assert_eq!(
            result.expires,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        assert_eq!(result.manifest, Some(ManifestKind::Hls));
        assert_eq!(result.filename.as_deref(), Some("Merge Movie"));
        Ok(())
    }

    #[tokio::test]
    async fn streaming_community_without_props_falls_back_to_generic_html() -> TestResult {
        let server = TestServer::start().await?;
        let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
        let origin = Url::parse(&probe)?.origin().ascii_serialization();
        // A watch-shaped page without StreamingCommunity props keeps the
        // generic HTML behaviour: a download link resolves, a plain page does
        // not.
        let with_link = server.route("/watch/555", |_| {
            Reply::html(
                "<html><body><a download href=\"/files/movie.bin\">download</a></body></html>",
            )
        });
        let empty = server.route("/watch/556", |_| {
            Reply::html("<html><body><p>nothing</p></body></html>")
        });
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let result = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&with_link)?)
            .await?;
        assert_eq!(result.url.as_str(), format!("{origin}/files/movie.bin"));
        assert_eq!(result.filename, None);
        assert_eq!(result.manifest, None);
        let error = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&empty)?)
            .await;
        assert!(matches!(error, Err(ResolveError::NoDownload)), "{error:?}");
        Ok(())
    }

    #[tokio::test]
    async fn streaming_community_watch_challenge_requires_verification() -> TestResult {
        let server = TestServer::start().await?;
        let mut headers = HeaderMap::new();
        headers.insert("cf-mitigated", HeaderValue::from_static("challenge"));
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
        let watch = server.route("/it/watch/888", move |_| {
            Reply::Response(
                StatusCode::FORBIDDEN,
                headers.clone(),
                "<html><body>challenge</body></html>".to_owned(),
            )
        });
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let error = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&watch)?)
            .await;
        assert!(
            matches!(error, Err(ResolveError::VerificationRequired)),
            "{error:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn streaming_community_embed_forbidden_propagates_status() -> TestResult {
        let server = TestServer::start().await?;
        let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
        let origin = Url::parse(&probe)?.origin().ascii_serialization();
        let referer_seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let embed = {
            let seen = Arc::clone(&referer_seen);
            server.route("/embed/gone", move |request| {
                *locked(&seen) = request
                    .headers
                    .get(header::REFERER)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                Reply::status(StatusCode::FORBIDDEN)
            })
        };
        let _iframe = server.route("/it/iframe/gone", move |_| {
            Reply::html(format!(
                "<html><body><iframe src=\"{embed}\"></iframe></body></html>"
            ))
        });
        let watch = server.route("/it/watch/999", {
            let origin = origin.clone();
            move |_| {
                Reply::html(watch_page(
                    Some(origin.as_str()),
                    "/it/iframe/gone",
                    "Gone Movie",
                    None,
                ))
            }
        });
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let error = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&watch)?)
            .await;
        // The embed fetch carried the Referer, yet the host still refused: the
        // error propagates after the fresh-chain retry also failed.
        assert_eq!(
            locked(&referer_seen).as_deref(),
            Some(format!("{origin}/it/iframe/gone").as_str())
        );
        assert!(
            matches!(error, Err(ResolveError::Status(StatusCode::FORBIDDEN))),
            "{error:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn streaming_community_retries_whole_chain_after_expired_embed_token() -> TestResult {
        let server = TestServer::start().await?;
        let probe = server.route("/probe", |_| Reply::status(StatusCode::NOT_FOUND));
        let origin = Url::parse(&probe)?.origin().ascii_serialization();
        let watch_hits = Arc::new(Mutex::new(0_u32));
        let embed_hits = Arc::new(Mutex::new(0_u32));
        let _embed = {
            let hits = Arc::clone(&embed_hits);
            server.route("/embed/retry", move |request| {
                *locked(&hits) += 1;
                let fresh = request.uri.query().is_some_and(|query| query.contains("v=2"));
                if fresh && request.headers.contains_key(header::REFERER) {
                    Reply::html(
                        "<html><body><script>\n\
                         window.masterPlaylist = { params: { 'token': 'fresh-tok', 'expires': '1900000000' }, url: '/playlist/fresh' };\n\
                         </script></body></html>",
                    )
                } else {
                    Reply::status(StatusCode::GONE)
                }
            })
        };
        let _iframe = server.route("/it/iframe/retry", move |request| {
            let query = request.uri.query().unwrap_or_default();
            Reply::html(format!(
                "<html><body><iframe src=\"/embed/retry?{query}\"></iframe></body></html>"
            ))
        });
        let watch = server.route("/it/watch/410", {
            let origin = origin.clone();
            let hits = Arc::clone(&watch_hits);
            move |_| {
                let mut count = locked(&hits);
                *count += 1;
                Reply::html(watch_page(
                    Some(origin.as_str()),
                    &format!("/it/iframe/retry?v={count}"),
                    "Retry Movie",
                    None,
                ))
            }
        });
        let ctx = Resolver::new(None)?.context(&CancellationToken::new());
        let result = Builtin::StreamingCommunity
            .resolve(&ctx, &Url::parse(&watch)?)
            .await?;
        // The expired embed token (410) re-ran the chain from the watch page,
        // so the second iframe/embed pair carried fresh tokens.
        assert_eq!(*locked(&watch_hits), 2);
        assert_eq!(*locked(&embed_hits), 2);
        assert_eq!(result.url.path(), "/playlist/fresh");
        let query = query_map(result.url.query().unwrap_or_default());
        assert_eq!(query.get("token").map(String::as_str), Some("fresh-tok"));
        assert_eq!(result.filename.as_deref(), Some("Retry Movie"));
        Ok(())
    }
}
