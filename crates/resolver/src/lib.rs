//! Resolves public download links and inspects pages without executing their scripts.

mod accounts;
mod browser;
mod containers;
mod grabber;
mod http;
mod plugins;
mod recipes;

pub use accounts::{HosterAccount, HosterCredentials, KeyringAccounts};
pub use containers::{
    ContainerFile, DlcKeyService, ImportedLink, ImportedPackage, import_dlc, import_file, links,
};
pub use grabber::{Candidate, CandidateGroup, PageAnalysis, ScoreReason, analyze_html};
pub use plugins::{Builtin, FUCKINGFAST_HOSTS, IndexCrawler};
pub use recipes::{Recipe, RecipeStep};
pub use ruscello_browser::{
    BrowserOptions,
    import::Browser as InstalledBrowser,
    protocol::{Failure as BrowserFailure, Locale as BrowserLocale, Session as BrowserSession},
};

use std::{
    fmt,
    future::Future,
    num::NonZeroUsize,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime},
};

use reqwest::{
    Method, RequestBuilder, StatusCode, Url,
    cookie::CookieStore,
    header::{self, HeaderMap},
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("invalid HTTP link")]
    InvalidLink,
    #[error("the host returned HTTP {0}")]
    Status(StatusCode),
    #[error("the host request failed")]
    Request(#[source] reqwest::Error),
    #[error("the host requires browser verification")]
    VerificationRequired,
    #[error(transparent)]
    Browser(BrowserFailure),
    #[error("the page does not expose a supported download")]
    NoDownload,
    #[error("select at least one episode from this season")]
    SeasonSelectionRequired,
    #[error("the page or container exceeds the size limit")]
    TooLarge,
    #[error("the import file could not be read")]
    Read(#[from] std::io::Error),
    #[error("the download container is invalid")]
    InvalidContainer,
    #[error("the DLC key service is unavailable")]
    KeyService,
    #[error("the recipe is invalid")]
    InvalidRecipe,
    #[error("a recipe file is invalid: {0}")]
    RecipeFile(PathBuf),
    #[error("the hoster account details are invalid")]
    InvalidAccount,
    #[error("the operating system credential store is unavailable")]
    Keyring,
    #[error("the host requires an account token")]
    AccountRequired,
    #[error("link resolution was cancelled")]
    Cancelled,
}

impl From<reqwest::Error> for ResolveError {
    fn from(error: reqwest::Error) -> Self {
        Self::Request(error.without_url())
    }
}

impl From<BrowserFailure> for ResolveError {
    fn from(error: BrowserFailure) -> Self {
        match error {
            BrowserFailure::VerificationRequired => Self::VerificationRequired,
            BrowserFailure::Cancelled => Self::Cancelled,
            BrowserFailure::NoDownload => Self::NoDownload,
            error => Self::Browser(error),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HosterLimits {
    pub connections: Option<NonZeroUsize>,
    pub parallel_downloads: Option<NonZeroUsize>,
}

impl HosterLimits {
    pub const SERIAL: Self = Self {
        connections: Some(NonZeroUsize::MIN),
        parallel_downloads: Some(NonZeroUsize::MIN),
    };
}

/// Streaming manifest container hinted by a resolver plugin, independently of the URL shape.
///
/// Tokenised manifest URLs often carry no recognised extension, so extension-based
/// detection cannot route them to the media pipeline (ADR-0016).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestKind {
    /// Apple HTTP Live Streaming master playlist.
    Hls,
}

/// A season collection inspected without resolving any of its episode manifests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Season {
    pub title: String,
    pub number: u64,
    pub episodes: Vec<SeasonEpisode>,
}

/// One selectable episode. `watch_url` is always a watch-page URL; downloading
/// resolves that URL again so short-lived stream tokens are never cached here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeasonEpisode {
    pub id: String,
    pub number: Option<u64>,
    pub name: String,
    pub duration_secs: Option<u64>,
    pub watch_url: String,
    pub filename: String,
}

#[derive(Clone)]
pub struct Resolution {
    pub url: Url,
    pub headers: HeaderMap,
    pub limits: HosterLimits,
    pub expires: Option<SystemTime>,
    pub filename: Option<String>,
    pub manifest: Option<ManifestKind>,
}

impl fmt::Debug for Resolution {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Resolution")
            .field("limits", &self.limits)
            .field("expires", &self.expires)
            .finish_non_exhaustive()
    }
}

pub type ResolveFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ResolveError>> + Send + 'a>>;

pub trait HostPlugin: fmt::Debug + Send + Sync {
    fn name(&self) -> &str;
    fn matches(&self, url: &Url) -> bool;
    fn requires_browser(&self) -> bool {
        false
    }
    /// Whether resolution can return a media manifest hint (for example an HLS master playlist).
    fn resolves_manifest(&self) -> bool {
        false
    }
    fn limits(&self) -> HosterLimits {
        HosterLimits::default()
    }
    fn resolve<'a>(&'a self, ctx: &'a Context, url: &'a Url) -> ResolveFuture<'a, Resolution>;
}

pub trait CrawlerPlugin: fmt::Debug + Send + Sync {
    fn matches(&self, url: &Url) -> bool;
    fn crawl<'a>(&'a self, ctx: &'a Context, url: &'a Url) -> ResolveFuture<'a, PageAnalysis>;
}

/// Collection plugins inspect a season page without turning it into a direct
/// download. Episode watch URLs are deliberately left for later resolution.
pub trait SeasonPlugin: fmt::Debug + Send + Sync {
    fn name(&self) -> &str;
    fn matches(&self, url: &Url) -> bool;
    fn inspect<'a>(&'a self, ctx: &'a Context, url: &'a Url) -> ResolveFuture<'a, Season>;
}

pub trait AccountStore: fmt::Debug + Send + Sync {
    fn get(&self, host: String) -> ResolveFuture<'_, Option<HosterCredentials>>;
}

/// Implemented by a browser helper capable of presenting verification to the user.
pub trait Browser: fmt::Debug + Send + Sync {
    fn resolve<'a>(
        &'a self,
        url: &'a Url,
        recipe: Option<&'a Recipe>,
        cancellation: &'a CancellationToken,
    ) -> ResolveFuture<'a, Resolution>;

    fn inspect<'a>(
        &'a self,
        _url: &'a Url,
        _cancellation: &'a CancellationToken,
    ) -> ResolveFuture<'a, BrowserPage> {
        Box::pin(std::future::ready(Err(ResolveError::VerificationRequired)))
    }

    fn verify<'a>(
        &'a self,
        _url: &'a Url,
        _locale: BrowserLocale,
        _cancellation: &'a CancellationToken,
    ) -> ResolveFuture<'a, BrowserSession> {
        Box::pin(std::future::ready(Err(BrowserFailure::Unavailable.into())))
    }

    fn read_session<'a>(
        &'a self,
        _url: &'a Url,
        _cancellation: &'a CancellationToken,
    ) -> ResolveFuture<'a, BrowserSession> {
        Box::pin(std::future::ready(Ok(BrowserSession::default())))
    }
}

pub struct BrowserPage {
    pub url: Url,
    pub html: String,
    pub resources: Vec<Url>,
    pub session: BrowserSession,
}

impl fmt::Debug for BrowserPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserPage").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct Resolver {
    client: reqwest::Client,
    cookies: Arc<reqwest::cookie::Jar>,
    plugins: Vec<Arc<dyn HostPlugin>>,
    crawlers: Vec<Arc<dyn CrawlerPlugin>>,
    season_plugins: Vec<Arc<dyn SeasonPlugin>>,
    recipes: Option<PathBuf>,
    browser: Option<Arc<dyn Browser>>,
    native_browser: Option<browser::NativeBrowser>,
    sessions: browser::Sessions,
    accounts: Arc<dyn AccountStore>,
}

impl Resolver {
    pub fn new(recipes: Option<PathBuf>) -> Result<Self, ResolveError> {
        let cookies = Arc::new(reqwest::cookie::Jar::default());
        let client = http::client().cookie_provider(cookies.clone()).build()?;
        Ok(Self {
            client,
            cookies,
            plugins: Builtin::ALL
                .into_iter()
                .map(|plugin| Arc::new(plugin) as Arc<dyn HostPlugin>)
                .collect(),
            crawlers: vec![Arc::new(IndexCrawler)],
            season_plugins: vec![
                Arc::new(plugins::StreamingCommunitySeason) as Arc<dyn SeasonPlugin>
            ],
            recipes,
            browser: None,
            native_browser: None,
            sessions: browser::Sessions::default(),
            accounts: Arc::new(KeyringAccounts),
        })
    }

    pub fn with_plugin(mut self, plugin: impl HostPlugin + 'static) -> Self {
        self.plugins.insert(0, Arc::new(plugin));
        self
    }

    pub fn with_browser(mut self, browser: impl Browser + 'static) -> Self {
        self.browser = Some(Arc::new(browser));
        self
    }

    pub fn with_browser_helper(mut self, options: BrowserOptions, enabled: bool) -> Self {
        let browser = browser::NativeBrowser::new(options, enabled);
        self.native_browser = Some(browser.clone());
        self.with_browser(browser)
    }

    pub fn enable_browser_helper(&self, enabled: bool) {
        if let Some(browser) = &self.native_browser {
            browser.enable(enabled);
        }
        if !enabled {
            self.sessions.clear();
        }
    }

    pub async fn stop_browser_helper(&self) {
        if let Some(browser) = &self.native_browser {
            browser.stop().await;
        }
    }

    pub async fn verify(
        &self,
        url: &Url,
        locale: BrowserLocale,
        cancellation: &CancellationToken,
    ) -> Result<(), ResolveError> {
        http::validate(url)?;
        let browser = self.browser.as_ref().ok_or(BrowserFailure::Unavailable)?;
        let session = browser.verify(url, locale, cancellation).await?;
        if session.user_agent.is_empty() {
            return Err(BrowserFailure::Unavailable.into());
        }
        self.sessions.store(url, session, true);
        Ok(())
    }

    pub async fn import_browser_cookies(
        &self,
        browser: InstalledBrowser,
        url: &Url,
    ) -> Result<usize, ResolveError> {
        http::validate(url)?;
        let helper = self
            .native_browser
            .as_ref()
            .ok_or(BrowserFailure::Unavailable)?;
        let (count, session) = helper.import(browser, url).await?;
        self.sessions.store(url, session, count > 0);
        Ok(count)
    }

    /// Stores session cookies, user agent, and optional referer supplied by an authenticated client (e.g. browser extension).
    pub fn import_session_cookies(
        &self,
        url: &Url,
        mut session: BrowserSession,
        referer: Option<&str>,
    ) -> Result<usize, ResolveError> {
        http::validate(url)?;
        if session.user_agent.trim().is_empty() {
            session.user_agent = concat!("Ruscello/", env!("CARGO_PKG_VERSION")).to_owned();
        }
        session.cookies.retain(|cookie| !cookie.trim().is_empty());
        let count = session.cookies.len();
        self.sessions
            .store_with_referer(url, session, referer, true);
        Ok(count)
    }

    pub fn session_version(&self, url: &Url) -> u64 {
        self.sessions.version(url)
    }

    pub fn session_headers(&self, url: &Url) -> reqwest::header::HeaderMap {
        self.sessions.headers(url)
    }

    pub fn with_crawler(mut self, crawler: impl CrawlerPlugin + 'static) -> Self {
        self.crawlers.insert(0, Arc::new(crawler));
        self
    }

    pub fn with_season_plugin(mut self, plugin: impl SeasonPlugin + 'static) -> Self {
        self.season_plugins.insert(0, Arc::new(plugin));
        self
    }

    pub fn with_accounts(mut self, accounts: impl AccountStore + 'static) -> Self {
        self.accounts = Arc::new(accounts);
        self
    }

    pub fn builtin(&self, url: &Url) -> Option<&dyn HostPlugin> {
        self.plugins
            .iter()
            .find(|plugin| plugin.matches(url))
            .map(AsRef::as_ref)
    }

    /// Returns the collection plugin for a season URL, if one is registered.
    pub fn season_plugin(&self, url: &Url) -> Option<&dyn SeasonPlugin> {
        self.season_plugins
            .iter()
            .find(|plugin| plugin.matches(url))
            .map(AsRef::as_ref)
    }

    pub fn is_season_url(&self, url: &Url) -> bool {
        self.season_plugin(url).is_some()
    }

    /// Inspects only the season page and its episode metadata. No episode watch
    /// URL or manifest is resolved during this operation (ADR-0017).
    pub async fn inspect_season(
        &self,
        url: &Url,
        cancellation: &CancellationToken,
    ) -> Result<Option<Season>, ResolveError> {
        http::validate(url)?;
        let Some(plugin) = self.season_plugin(url) else {
            return Ok(None);
        };
        let ctx = self.context(cancellation);
        tokio::select! {
            () = cancellation.cancelled() => Err(ResolveError::Cancelled),
            result = plugin.inspect(&ctx, url) => result.map(Some),
        }
    }

    /// Returns whether the matching plugin can resolve `url` to an adaptive media manifest.
    pub async fn resolves_media_manifest(&self, url: &Url) -> Result<bool, ResolveError> {
        let recipes = recipes::load(self.recipes.as_deref()).await?;
        Ok(find_plugin(&recipes, self, url).is_some_and(HostPlugin::resolves_manifest))
    }

    pub async fn limits(&self, url: &Url) -> Result<HosterLimits, ResolveError> {
        let recipes = recipes::load(self.recipes.as_deref()).await?;
        Ok(find_plugin(&recipes, self, url).map_or_else(HosterLimits::default, HostPlugin::limits))
    }

    /// A direct URL remains the HTTP engine's source. Only known hosters and recipes require an extra request.
    pub async fn resolve(
        &self,
        url: &Url,
        cancellation: &CancellationToken,
    ) -> Result<Option<Resolution>, ResolveError> {
        self.resolve_with_xfs(url, cancellation, false).await
    }

    pub async fn resolve_with_xfs(
        &self,
        url: &Url,
        cancellation: &CancellationToken,
        allow_generic_xfs: bool,
    ) -> Result<Option<Resolution>, ResolveError> {
        http::validate(url)?;
        let ctx = self.context(cancellation);
        tokio::select! {
            () = cancellation.cancelled() => Err(ResolveError::Cancelled),
            result = self.resolve_inner(url, &ctx, allow_generic_xfs) => result,
        }
    }

    /// Resolves again after HTTP rejects an existing transfer representation.
    pub async fn recover_link(
        &self,
        url: &Url,
        cancellation: &CancellationToken,
        allow_generic_xfs: bool,
        prefer_browser: bool,
    ) -> Result<Option<Resolution>, ResolveError> {
        http::validate(url)?;
        let ctx = self.context(cancellation);
        let recipes = recipes::load(self.recipes.as_deref()).await?;
        let fallback = allow_generic_xfs.then_some(&Builtin::XFileSharing as &dyn HostPlugin);
        let recover = async {
            if let Some(plugin) = find_plugin(&recipes, self, url).or(fallback) {
                let recipe = recipes.iter().find(|recipe| recipe.matches(url));
                if prefer_browser
                    && self.browser.is_some()
                    && !plugin.requires_browser()
                    && self.session_version(url) != 0
                {
                    let xfs =
                        (plugin.name() == Builtin::XFileSharing.name()).then(Recipe::xfs_browser);
                    let fallback = self
                        .browser_fallback(url, recipe.or(xfs.as_ref()), &ctx, plugin.limits())
                        .await;
                    if !matches!(fallback, Err(ResolveError::NoDownload)) {
                        return fallback.map(Some);
                    }
                }
                return self.resolve_inner(url, &ctx, allow_generic_xfs).await;
            }
            let response = ctx
                .get(url.clone())
                .header(header::RANGE, "bytes=0-")
                .send()
                .await?;
            if http::is_html(&response) {
                let base = response.url().clone();
                let body = match http::page(response).await {
                    Ok(body) => body,
                    Err(ResolveError::VerificationRequired) => {
                        return self
                            .browser_verification_fallback(url, None, &ctx, HosterLimits::default())
                            .await;
                    }
                    Err(error) => return Err(error),
                };
                let resolved = plugins::resolve_generic_html(&ctx, &base, &body).await;
                return match resolved {
                    Ok(Some(direct)) => Ok(Some(ctx.direct(direct, url, HosterLimits::default()))),
                    Ok(None) | Err(ResolveError::VerificationRequired) => {
                        if plugins::is_countdown_page(&body)
                            && !plugins::has_countdown_captcha(&body)
                            && self.browser.is_some()
                        {
                            let countdown = Recipe::countdown_browser();
                            return self
                                .browser_verification_fallback(
                                    url,
                                    Some(&countdown),
                                    &ctx,
                                    HosterLimits::SERIAL,
                                )
                                .await;
                        }
                        if plugins::is_countdown_page(&body) {
                            Err(ResolveError::VerificationRequired)
                        } else {
                            resolved.and(Err(ResolveError::NoDownload))
                        }
                    }
                    Err(error) => Err(error),
                };
            }
            let result = http::status(&response)
                .map(|()| Some(ctx.direct(response.url().clone(), url, HosterLimits::default())));
            if matches!(result, Err(ResolveError::VerificationRequired)) {
                return self
                    .browser_verification_fallback(url, None, &ctx, HosterLimits::default())
                    .await;
            }
            result
        };
        tokio::select! {
            () = cancellation.cancelled() => Err(ResolveError::Cancelled),
            result = recover => result,
        }
    }

    async fn resolve_inner(
        &self,
        url: &Url,
        ctx: &Context,
        allow_generic_xfs: bool,
    ) -> Result<Option<Resolution>, ResolveError> {
        let recipes = recipes::load(self.recipes.as_deref()).await?;
        let recipe = recipes.iter().find(|recipe| recipe.matches(url));
        let fallback = allow_generic_xfs.then_some(&Builtin::XFileSharing as &dyn HostPlugin);
        let plugin = find_plugin(&recipes, self, url).or(fallback);
        if let Some(mut resolution) = self
            .native_browser
            .as_ref()
            .and_then(|browser| browser.take_verified_download(url))
        {
            if let Some(plugin) = plugin {
                resolution.limits = plugin.limits();
            }
            http::validate(&resolution.url)?;
            tracing::debug!("Using download URL captured during browser verification");
            return Ok(Some(resolution));
        }
        let Some(plugin) = plugin else {
            let headers = self.sessions.headers(url);
            return Ok((!headers.is_empty())
                .then(|| http::direct(url.clone(), url, HosterLimits::default(), headers)));
        };
        let result = if plugin.requires_browser() {
            Err(ResolveError::VerificationRequired)
        } else {
            plugin.resolve(ctx, url).await
        };
        let resolution = match (result, &self.browser) {
            (Err(ResolveError::VerificationRequired), Some(_)) => {
                let xfs = (plugin.name() == Builtin::XFileSharing.name()).then(Recipe::xfs_browser);
                self.browser_fallback(url, recipe.or(xfs.as_ref()), ctx, plugin.limits())
                    .await?
            }
            (result, _) => result?,
        };
        http::validate(&resolution.url)?;
        tracing::debug!(plugin = plugin.name(), "Resolved hoster link");
        Ok(Some(resolution))
    }

    async fn browser_verification_fallback(
        &self,
        url: &Url,
        recipe: Option<&Recipe>,
        ctx: &Context,
        limits: HosterLimits,
    ) -> Result<Option<Resolution>, ResolveError> {
        match self.browser_fallback(url, recipe, ctx, limits).await {
            Err(ResolveError::NoDownload) => Err(ResolveError::VerificationRequired),
            result => result.map(Some),
        }
    }

    async fn browser_fallback(
        &self,
        url: &Url,
        recipe: Option<&Recipe>,
        ctx: &Context,
        limits: HosterLimits,
    ) -> Result<Resolution, ResolveError> {
        let browser = self
            .browser
            .as_ref()
            .ok_or(ResolveError::VerificationRequired)?;
        let mut resolution = browser
            .resolve(url, recipe, &ctx.cancellation)
            .await
            .map_err(|error| {
                if matches!(
                    error,
                    ResolveError::Browser(
                        BrowserFailure::Unavailable
                            | BrowserFailure::ProfileInUse
                            | BrowserFailure::Timeout
                    )
                ) {
                    ResolveError::VerificationRequired
                } else {
                    error
                }
            })?;
        resolution.limits = limits;
        Ok(resolution)
    }

    pub async fn inspect(
        &self,
        url: &Url,
        cancellation: &CancellationToken,
    ) -> Result<PageAnalysis, ResolveError> {
        http::validate(url)?;
        let ctx = self.context(cancellation);
        tokio::select! {
            () = cancellation.cancelled() => Err(ResolveError::Cancelled),
            result = self.inspect_inner(url, &ctx) => result,
        }
    }

    pub async fn inspect_browser(
        &self,
        url: &Url,
        cancellation: &CancellationToken,
    ) -> Result<PageAnalysis, ResolveError> {
        http::validate(url)?;
        let browser = self.browser.as_ref().ok_or(BrowserFailure::Unavailable)?;
        let page = browser.inspect(url, cancellation).await?;
        http::validate(&page.url)?;
        if page.html.len() > http::PAGE_LIMIT {
            return Err(ResolveError::TooLarge);
        }
        if page.html.is_empty() && page.resources.is_empty() {
            return Ok(PageAnalysis::direct(page.url, None));
        }
        self.sessions.store(&page.url, page.session, false);
        let ctx = self.context(cancellation);
        let mut analysis = ctx
            .analyze_page(&page.url, &page.html, &page.resources)
            .await;
        grabber::probe(&ctx, &page.url, &mut analysis).await;
        Ok(analysis)
    }

    async fn inspect_inner(&self, url: &Url, ctx: &Context) -> Result<PageAnalysis, ResolveError> {
        let recipes = recipes::load(self.recipes.as_deref()).await?;
        if let Some(plugin) = find_plugin(&recipes, self, url)
            && !Builtin::ALL
                .iter()
                .any(|builtin| builtin.name() == plugin.name() && builtin.collection(url))
        {
            if plugin.name() == Builtin::Gofile.name()
                && !url.query_pairs().any(|(key, _)| key == "file")
            {
                return plugins::inspect_gofile(ctx, url).await;
            }
            return Ok(PageAnalysis::hoster(url.clone(), plugin.name()));
        }
        let crawler = self
            .crawlers
            .iter()
            .find(|crawler| crawler.matches(url))
            .ok_or(ResolveError::NoDownload)?;
        match (crawler.crawl(ctx, url).await, &self.browser) {
            (Err(ResolveError::VerificationRequired), Some(_)) => self
                .inspect_browser(url, &ctx.cancellation)
                .await
                .map_err(|error| {
                    if matches!(
                        error,
                        ResolveError::Browser(
                            BrowserFailure::Unavailable | BrowserFailure::ProfileInUse
                        )
                    ) {
                        ResolveError::VerificationRequired
                    } else {
                        error
                    }
                }),
            (result, _) => result,
        }
    }

    fn context(&self, cancellation: &CancellationToken) -> Context {
        Context {
            resolver: self.clone(),
            cancellation: cancellation.clone(),
        }
    }
}

fn find_plugin<'a>(
    recipes: &'a [Recipe],
    resolver: &'a Resolver,
    url: &Url,
) -> Option<&'a dyn HostPlugin> {
    recipes
        .iter()
        .find(|recipe| recipe.matches(url))
        .map(|recipe| recipe as &dyn HostPlugin)
        .or_else(|| resolver.builtin(url))
}

#[derive(Debug, Clone)]
pub struct Context {
    resolver: Resolver,
    pub cancellation: CancellationToken,
}

impl Context {
    pub fn client(&self) -> &reqwest::Client {
        &self.resolver.client
    }

    fn request(&self, method: Method, url: Url) -> RequestBuilder {
        let headers = self.resolver.sessions.headers(&url);
        self.client().request(method, url).headers(headers)
    }

    pub fn get(&self, url: Url) -> RequestBuilder {
        self.request(Method::GET, url)
    }

    pub fn post(&self, url: Url) -> RequestBuilder {
        self.request(Method::POST, url)
    }

    pub fn head(&self, url: Url) -> RequestBuilder {
        self.request(Method::HEAD, url)
    }

    pub async fn account(&self, host: &str) -> Result<Option<HosterCredentials>, ResolveError> {
        self.resolver.accounts.get(host.to_owned()).await
    }

    pub async fn analyze_page(&self, base: &Url, body: &str, resources: &[Url]) -> PageAnalysis {
        use tokio::io::AsyncReadExt as _;
        let mut sources = String::new();
        if let Some(directory) = &self.resolver.recipes
            && let Ok(file) = tokio::fs::File::open(directory.join("blocked-hosts.txt")).await
        {
            let _ = file.take(1024 * 1024).read_to_string(&mut sources).await;
        }
        grabber::analyze_with_filter(base, body, resources, &grabber::read_hosts(&sources))
    }

    pub async fn wait(&self, duration: Duration) -> Result<(), ResolveError> {
        tokio::select! {
            () = self.cancellation.cancelled() => Err(ResolveError::Cancelled),
            () = tokio::time::sleep(duration) => Ok(()),
        }
    }

    pub fn direct(&self, url: Url, referer: &Url, limits: HosterLimits) -> Resolution {
        let mut headers = self.resolver.sessions.headers(&url);
        if !headers.contains_key(header::COOKIE)
            && let Some(mut cookie) = self.resolver.cookies.cookies(&url)
        {
            cookie.set_sensitive(true);
            headers.insert(header::COOKIE, cookie);
        }
        http::direct(url, referer, limits, headers)
    }
}
