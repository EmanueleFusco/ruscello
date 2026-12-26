use std::{
    fmt, io,
    net::SocketAddr,
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    sync::Arc,
};

use ruscello_core::{
    CategoryId, Download, DownloadId, FailureReason, Package, PackageId, Priority, Source, Status,
    Tag, TorrentSource,
};
use ruscello_storage::{Change, DatabaseRecovery, Storage, StorageError};
use ruscello_torrent::{
    TorrentDetailsSnapshot, TorrentError, TorrentInspection, TorrentManager,
    TorrentSessionTelemetry, TorrentSettings,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    AutomationSettings, CategorySettings, Clock, DiskPolicy, DownloadProgress, FtpCredentials,
    HttpError, MediaEngine, MediaError, MediaInspection, MediaRequest, MediaWarning,
    PostProcessStage, PowerController, QueueCompletionAction, ScheduleDecision,
    SidecarBinaryStatus, SidecarEndpoints, SidecarKind, SidecarSettings, SidecarsStatus,
    SleepInhibitor, StartupError, categories::CategoryBook, media_bridge, recover_queue,
    scheduler::Scheduler,
};

pub(super) const LIMITS_KEY: &str = "scheduler_limits";
pub(super) const TORRENT_SETTINGS_KEY: &str = "torrent_settings";
pub(super) const AUTOMATION_SETTINGS_KEY: &str = "automation_settings";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub concurrent_downloads: NonZeroUsize,
    pub connections_per_host: NonZeroUsize,
    pub connections_per_download: NonZeroUsize,
    pub fuckingfast_batch: bool,
    pub bandwidth: Option<NonZeroU64>,
    pub retries: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            concurrent_downloads: NonZeroUsize::MIN.saturating_add(2),
            connections_per_host: NonZeroUsize::MIN.saturating_add(7),
            connections_per_download: NonZeroUsize::MIN.saturating_add(3),
            fuckingfast_batch: false,
            bandwidth: None,
            retries: 8,
        }
    }
}

impl Limits {
    pub const FUCKINGFAST_CONNECTIONS_PER_HOST: NonZeroUsize = NonZeroUsize::MIN.saturating_add(99);

    pub(super) fn host_override(self, url: &crate::Url) -> bool {
        self.fuckingfast_batch
            && matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| {
                ruscello_resolver::FUCKINGFAST_HOSTS.contains(&host.trim_end_matches('.'))
            })
    }

    pub(super) fn configure_hosts(self, hosts: &ruscello_http::HostConnections) {
        let overrides = ruscello_resolver::FUCKINGFAST_HOSTS
            .map(|host| (host, Self::FUCKINGFAST_CONNECTIONS_PER_HOST));
        hosts.set_limits(
            self.connections_per_host,
            if self.fuckingfast_batch {
                &overrides
            } else {
                &[]
            },
        );
    }
}

#[derive(Clone)]
pub struct EngineOptions {
    pub database: PathBuf,
    pub destination: PathBuf,
    pub recovery_directories: Vec<PathBuf>,
    /// Uses a separate working volume for new downloads when configured.
    pub temporary_directory: Option<PathBuf>,
    pub disk: DiskPolicy,
    /// Initial limits for a database without saved limits.
    pub limits: Limits,
    /// A starting profile for newly created databases, persisted before opening the queue.
    pub new_profile_limits: Option<Limits>,
    /// Root directory for BitTorrent session persistence and cached metadata.
    pub data_dir: Option<PathBuf>,
    /// Initial BitTorrent session settings when not yet persisted in storage.
    pub torrent: TorrentSettings,
    /// Whether to initialize the BitTorrent session eagerly on startup.
    pub eager_torrent_session: bool,
    /// Shared resolver, including the recipe folder and optional browser integration.
    pub resolver: Option<crate::Resolver>,
    pub browser: Option<crate::BrowserOptions>,
    pub browser_enabled: bool,
    pub dlc_service: Option<crate::DlcKeyService>,
    /// Initial consent, auto-update, and custom path overrides for optional media sidecars.
    pub sidecars: SidecarSettings,
    /// Optional custom GitHub release API URLs for sidecars (used in offline tests).
    pub sidecar_endpoints: Option<SidecarEndpoints>,
    /// Initial scheduler, completion action, sleep inhibition, extraction, and watch folder settings.
    pub automation: AutomationSettings,
    /// Optional clock override for deterministic scheduler tests.
    pub clock: Option<Arc<dyn Clock>>,
    /// Optional sleep inhibitor override (defaults to OS platform inhibitor).
    pub sleep_inhibitor: Option<Arc<dyn SleepInhibitor>>,
    /// Optional system power controller override (defaults to OS sleep/shutdown).
    pub power_controller: Option<Arc<dyn PowerController>>,
    /// Additional DER-encoded trusted root certificates for FTPS transfers (primarily for tests).
    pub ftp_root_certificates: Vec<Vec<u8>>,
}

impl fmt::Debug for EngineOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineOptions")
            .field("database", &self.database)
            .field("destination", &self.destination)
            .field("limits", &self.limits)
            .field("automation", &self.automation)
            .field("has_custom_clock", &self.clock.is_some())
            .field("has_sleep_inhibitor", &self.sleep_inhibitor.is_some())
            .field("has_power_controller", &self.power_controller.is_some())
            .field("ftp_root_certs_count", &self.ftp_root_certificates.len())
            .finish_non_exhaustive()
    }
}

impl EngineOptions {
    pub fn new(database: PathBuf, destination: PathBuf) -> Self {
        Self {
            database,
            destination,
            recovery_directories: Vec::new(),
            temporary_directory: None,
            disk: DiskPolicy::default(),
            limits: Limits::default(),
            new_profile_limits: None,
            data_dir: None,
            torrent: TorrentSettings::offline_ephemeral(),
            eager_torrent_session: false,
            resolver: None,
            browser: None,
            browser_enabled: true,
            dlc_service: None,
            sidecars: SidecarSettings::default(),
            sidecar_endpoints: None,
            automation: AutomationSettings::default(),
            clock: None,
            sleep_inhibitor: None,
            power_controller: None,
            ftp_root_certificates: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AddDownload {
    pub source: Source,
    pub destination: Option<PathBuf>,
    pub package: Option<PackageId>,
    pub category: Option<CategoryId>,
    /// A filename supplied by a resolver or the add dialog for rule matching.
    pub filename_hint: Option<String>,
    pub size_hint: Option<u64>,
    /// Preferred output filename supplied explicitly by a container.
    pub output_filename: Option<String>,
    /// Alternate URLs for the same file; used only with an expected checksum.
    pub mirrors: Vec<crate::Url>,
    pub tags: Vec<Tag>,
    pub priority: Priority,
    pub start_immediately: bool,
    pub max_connections: Option<NonZeroUsize>,
    pub bandwidth: Option<NonZeroU64>,
    pub checksum: Option<String>,
    /// Selected 0-based file indices for BitTorrent downloads (`None` downloads all files).
    pub only_files: Option<Vec<usize>>,
    /// Pre-fetched canonical `.torrent` bytes from pre-add inspection.
    pub cached_torrent_bytes: Option<Vec<u8>>,
    /// Explicit resolved output folder preserved across resume/recheck.
    pub resolved_output_folder: Option<PathBuf>,
    /// Optional per-torrent seed ratio override (`millis / 1000.0`).
    pub seed_ratio_millis: Option<u32>,
    /// Optional per-torrent seeding time limit in minutes.
    pub seed_time_limit_minutes: Option<u64>,
    /// Optional initial peer addresses (primarily for direct peers or tests).
    pub initial_peers: Vec<SocketAddr>,
    /// Media format/stream selection metadata for HLS, DASH, or `yt-dlp` sources.
    pub media: Option<MediaRequest>,
    /// Optional transient credentials for FTP/FTPS downloads (held in memory only).
    pub ftp_credentials: Option<FtpCredentials>,
}

impl AddDownload {
    pub fn new(source: Source) -> Self {
        Self {
            source,
            destination: None,
            package: None,
            category: None,
            filename_hint: None,
            size_hint: None,
            output_filename: None,
            mirrors: Vec::new(),
            tags: Vec::new(),
            priority: Priority::default(),
            start_immediately: true,
            max_connections: None,
            bandwidth: None,
            checksum: None,
            only_files: None,
            cached_torrent_bytes: None,
            resolved_output_folder: None,
            seed_ratio_millis: None,
            seed_time_limit_minutes: None,
            initial_peers: Vec::new(),
            media: None,
            ftp_credentials: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EngineSnapshot {
    pub downloads: Vec<Download>,
    pub packages: Vec<Package>,
    pub limits: Limits,
    pub temporary_bandwidth: Option<NonZeroU64>,
    pub recovery: DatabaseRecovery,
    pub categories: CategorySettings,
    pub torrent: TorrentSettings,
    pub telemetry: TorrentSessionTelemetry,
    pub sidecars: SidecarSettings,
    pub automation: AutomationSettings,
    pub schedule: ScheduleDecision,
    pub completion_countdown: Option<(QueueCompletionAction, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressUpdate {
    pub id: DownloadId,
    pub progress: DownloadProgress,
}

/// Runtime upload/peer/seed telemetry reported per active BitTorrent download.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TorrentRuntimeProgress {
    pub id: DownloadId,
    pub download_rate_bps: u64,
    pub upload_rate_bps: u64,
    pub uploaded_bytes: u64,
    pub seed_ratio: f64,
    pub seed_elapsed_secs: u64,
    pub peers_connected: u32,
    pub peers_total: u32,
    pub seeders_connected: u32,
    pub eta_secs: Option<u64>,
    pub piece_count: u32,
    pub checking_existing_pieces: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineLog {
    DownloadFailed(FailureReason),
    DatabaseWriteFailed,
    CleanupFailed,
    DiskSpaceLow,
    TorrentSessionInitFailed,
    VerificationRequired,
    ChecksumVerified,
    ChecksumFailed,
    ArchiveExtracted,
    ArchiveExtractionFailed,
    PostProcessCommandExecuted,
    PostProcessCommandFailed,
    WatchFolderImported,
    SchedulePausedQueue,
    ScheduleResumedQueue,
    CompletionActionFailed,
    MediaWarning(MediaWarning),
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    Added(Box<Download>),
    Removed(DownloadId),
    Progress(Vec<ProgressUpdate>),
    TorrentProgress(Vec<TorrentRuntimeProgress>),
    TorrentTelemetry(TorrentSessionTelemetry),
    StatusChanged {
        id: DownloadId,
        status: Status,
    },
    QueueChanged,
    AutomationUpdated(Box<AutomationSettings>),
    ScheduleChanged(ScheduleDecision),
    PostProcessing {
        id: DownloadId,
        stage: PostProcessStage,
    },
    QueueCompleted {
        action: QueueCompletionAction,
    },
    CompletionCountdown {
        action: QueueCompletionAction,
        remaining_secs: u64,
    },
    CompletionCountdownCancelled,
    Log {
        id: Option<DownloadId>,
        message: EngineLog,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("a transfer could not save its checkpoint during shutdown")]
    ShutdownCheckpoint,
    #[error("the download engine has stopped")]
    Stopped,
    #[error("download ID does not exist")]
    UnknownDownload,
    #[error("another operation is stopping this download")]
    DownloadBusy,
    #[error("category ID does not exist")]
    UnknownCategory,
    #[error("category names and IDs must be valid and IDs must be unique")]
    InvalidCategory,
    #[error("category rule {0} is invalid")]
    InvalidCategoryRule(usize),
    #[error("this source is not supported by the download engine")]
    UnsupportedSource,
    #[error("the HTTP source is not a valid URL")]
    InvalidUrl,
    #[error("the download is not waiting for verification")]
    VerificationNotPending,
    #[error("the expected checksum is invalid")]
    InvalidChecksum(#[from] crate::ChecksumError),
    #[error("the engine could not allocate a download ID")]
    Identifier,
    #[error("a download file operation failed")]
    File(#[from] io::Error),
    #[error("saved engine settings are invalid")]
    Settings(#[from] serde_json::Error),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Startup(#[from] StartupError),
    #[error(transparent)]
    Transition(#[from] ruscello_core::InvalidTransition),
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error(transparent)]
    Torrent(#[from] TorrentError),
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error(transparent)]
    Resolver(#[from] crate::ResolveError),
    #[error("a file operation stopped unexpectedly")]
    Worker(#[from] tokio::task::JoinError),
}

pub(super) type Reply<T> = oneshot::Sender<Result<T, EngineError>>;

pub(super) enum Command {
    Add(
        Vec<(Option<String>, Vec<AddDownload>)>,
        Reply<Vec<DownloadId>>,
    ),
    Update(Update, Reply<()>),
    Snapshot(Reply<EngineSnapshot>),
    TorrentManager(Reply<Arc<TorrentManager>>),
    MediaContext(Reply<(MediaEngine, SidecarSettings)>),
    Verify(DownloadId, crate::BrowserLocale, Reply<()>),
    ResumeVerified(crate::Url, Reply<()>),
    Shutdown(Reply<()>),
}

pub(super) enum Update {
    Pause(DownloadId),
    Stop(DownloadId),
    Resume(DownloadId),
    ForceStart(DownloadId),
    ForceRecheck(DownloadId),
    SetTorrentFiles(DownloadId, Vec<usize>),
    Cancel(DownloadId, bool),
    Priority(DownloadId, Priority),
    Move(DownloadId, Option<DownloadId>),
    Limits(Limits),
    TemporaryBandwidth(Option<NonZeroU64>),
    Categories(CategorySettings),
    TorrentSettings(TorrentSettings),
    SidecarSettings(SidecarSettings),
    AutomationSettings(Box<AutomationSettings>),
    CancelCompletionAction,
    ScanWatchFolders,
}

/// Asynchronous queue control through a bounded mailbox and broadcast events.
#[derive(Debug, Clone)]
pub struct EngineHandle {
    commands: mpsc::Sender<Command>,
    events: broadcast::Sender<EngineEvent>,
    resolver: crate::Resolver,
    dlc_service: Option<crate::DlcKeyService>,
}

impl EngineHandle {
    pub async fn start(mut options: EngineOptions) -> Result<Self, EngineError> {
        options.destination = std::path::absolute(&options.destination)?;
        let resolver = match options.resolver.take() {
            Some(resolver) => resolver,
            None => crate::Resolver::new(None)?,
        };
        let resolver = if let Some(browser) = options.browser.take() {
            resolver.with_browser_helper(browser, options.browser_enabled)
        } else {
            resolver
        };
        let dlc_service = options.dlc_service.clone();
        options.temporary_directory = options
            .temporary_directory
            .as_deref()
            .map(std::path::absolute)
            .transpose()?;
        let (storage, recovery) = Storage::open(options.database.clone()).await?;
        options
            .recovery_directories
            .push(options.destination.clone());
        options
            .recovery_directories
            .extend(options.temporary_directory.clone());
        let mut directories = std::mem::take(&mut options.recovery_directories);
        for directory in &mut directories {
            *directory = std::path::absolute(&directory)?;
        }
        let snapshot = recover_queue(&storage, recovery, directories).await?;
        let saved_limits = snapshot
            .settings
            .get(LIMITS_KEY)
            .cloned()
            .map(serde_json::from_value)
            .transpose()?;
        if let Some(limits) = saved_limits {
            options.limits = limits;
        } else if recovery == DatabaseRecovery::Created
            && let Some(limits) = options.new_profile_limits
        {
            storage
                .apply(vec![Change::SaveSetting {
                    key: LIMITS_KEY.into(),
                    value: serde_json::to_value(limits)?,
                }])
                .await?;
            options.limits = limits;
        }
        options.torrent = snapshot
            .settings
            .get(TORRENT_SETTINGS_KEY)
            .cloned()
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or(options.torrent);
        options.sidecars = media_bridge::load_sidecar_settings(&snapshot, options.sidecars)?;
        options.automation = snapshot
            .settings
            .get(AUTOMATION_SETTINGS_KEY)
            .cloned()
            .map(serde_json::from_value::<AutomationSettings>)
            .transpose()?
            .unwrap_or(options.automation)
            .normalized();
        let categories = CategoryBook::load(&storage, &snapshot).await?;
        let (commands, receiver) = mpsc::channel(64);
        let (events, _) = broadcast::channel(256);
        let scheduler = Scheduler::new(
            storage,
            snapshot,
            recovery,
            options,
            categories,
            events.clone(),
            resolver.clone(),
        )
        .await?;
        tokio::spawn(Box::pin(scheduler.run(receiver)));
        Ok(Self {
            commands,
            events,
            resolver,
            dlc_service,
        })
    }

    pub async fn inspect_link(
        &self,
        url: &crate::Url,
        cancellation: &CancellationToken,
    ) -> Result<crate::PageAnalysis, EngineError> {
        Ok(self.resolver.inspect(url, cancellation).await?)
    }

    pub fn is_season_url(&self, url: &crate::Url) -> bool {
        self.resolver.is_season_url(url)
    }

    pub async fn inspect_season(
        &self,
        url: &crate::Url,
        cancellation: &CancellationToken,
    ) -> Result<Option<crate::Season>, EngineError> {
        Ok(self.resolver.inspect_season(url, cancellation).await?)
    }

    pub async fn inspect_link_in_browser(
        &self,
        url: &crate::Url,
        cancellation: &CancellationToken,
    ) -> Result<crate::PageAnalysis, EngineError> {
        Ok(self.resolver.inspect_browser(url, cancellation).await?)
    }

    pub async fn verify_link(
        &self,
        url: &crate::Url,
        locale: crate::BrowserLocale,
        cancellation: &CancellationToken,
    ) -> Result<(), EngineError> {
        self.resolver.verify(url, locale, cancellation).await?;
        self.request(|reply| Command::ResumeVerified(url.clone(), reply))
            .await
    }

    pub async fn open_verification(
        &self,
        id: DownloadId,
        locale: crate::BrowserLocale,
    ) -> Result<(), EngineError> {
        self.request(|reply| Command::Verify(id, locale, reply))
            .await
    }

    pub fn enable_browser_helper(&self, enabled: bool) {
        self.resolver.enable_browser_helper(enabled);
    }

    pub async fn import_browser_cookies(
        &self,
        browser: crate::InstalledBrowser,
        url: &crate::Url,
    ) -> Result<usize, EngineError> {
        let count = self.resolver.import_browser_cookies(browser, url).await?;
        if count > 0 {
            self.request(|reply| Command::ResumeVerified(url.clone(), reply))
                .await?;
        }
        Ok(count)
    }

    /// Stores session cookies, user agent, and optional referer forwarded by an authenticated client.
    pub async fn import_session_cookies(
        &self,
        url: &crate::Url,
        session: crate::BrowserSession,
        referer: Option<&str>,
    ) -> Result<usize, EngineError> {
        let count = self
            .resolver
            .import_session_cookies(url, session, referer)?;
        self.request(|reply| Command::ResumeVerified(url.clone(), reply))
            .await?;
        Ok(count)
    }

    /// Decrypts a `.dlc` container string into validated packages using the configured DLC service.
    pub async fn import_dlc_str(
        &self,
        raw: &str,
        name_fallback: Option<&str>,
        allow_dlc_fallback: bool,
    ) -> Result<Vec<crate::ImportedPackage>, EngineError> {
        let fallback = name_fallback.unwrap_or_default();
        if let Some(service) = &self.dlc_service {
            Ok(crate::import_dlc(raw, fallback, service).await?)
        } else {
            let service = crate::DlcKeyService::production(allow_dlc_fallback)?;
            Ok(crate::import_dlc(raw, fallback, &service).await?)
        }
    }

    pub async fn import_links(
        path: &Path,
        allow_dlc_fallback: bool,
    ) -> Result<crate::ContainerFile, EngineError> {
        let service = crate::DlcKeyService::production(allow_dlc_fallback)?;
        Ok(ruscello_resolver::import_file(path, &service).await?)
    }

    pub async fn inspect_container(
        &self,
        path: &Path,
        allow_dlc_fallback: bool,
    ) -> Result<crate::ContainerFile, EngineError> {
        if let Some(service) = &self.dlc_service {
            Ok(ruscello_resolver::import_file(path, service).await?)
        } else {
            Self::import_links(path, allow_dlc_fallback).await
        }
    }

    /// After lagging, obtain a snapshot before using further incremental events.
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }

    pub async fn snapshot(&self) -> Result<EngineSnapshot, EngineError> {
        self.request(Command::Snapshot).await
    }

    pub async fn add(&self, request: AddDownload) -> Result<DownloadId, EngineError> {
        self.add_many(vec![request])
            .await?
            .into_iter()
            .next()
            .ok_or(EngineError::Stopped)
    }

    pub async fn add_many(
        &self,
        requests: Vec<AddDownload>,
    ) -> Result<Vec<DownloadId>, EngineError> {
        self.add_groups(vec![(None, requests)]).await
    }

    /// Adds a named group and its downloads in the same queue transaction.
    pub async fn add_package(
        &self,
        name: String,
        requests: Vec<AddDownload>,
    ) -> Result<Vec<DownloadId>, EngineError> {
        self.add_groups(vec![(Some(name), requests)]).await
    }

    /// Writes all packages and their selected downloads in one transaction.
    pub async fn add_groups(
        &self,
        groups: Vec<(Option<String>, Vec<AddDownload>)>,
    ) -> Result<Vec<DownloadId>, EngineError> {
        self.request(|reply| Command::Add(groups, reply)).await
    }

    pub async fn pause(&self, id: DownloadId) -> Result<(), EngineError> {
        self.update(Update::Pause(id)).await
    }

    /// Halts an active, queued, paused, or seeding download without removing it from the queue.
    pub async fn stop(&self, id: DownloadId) -> Result<(), EngineError> {
        self.update(Update::Stop(id)).await
    }

    pub async fn resume(&self, id: DownloadId) -> Result<(), EngineError> {
        self.update(Update::Resume(id)).await
    }

    /// Promotes a download to the front of the queue while respecting resource limits.
    pub async fn force_start(&self, id: DownloadId) -> Result<(), EngineError> {
        self.update(Update::ForceStart(id)).await
    }

    pub async fn cancel(&self, id: DownloadId, delete_files: bool) -> Result<(), EngineError> {
        self.update(Update::Cancel(id, delete_files)).await
    }

    pub async fn set_priority(
        &self,
        id: DownloadId,
        priority: Priority,
    ) -> Result<(), EngineError> {
        self.update(Update::Priority(id, priority)).await
    }

    /// Moves a download before another entry, or to the end of the queue.
    pub async fn move_before(
        &self,
        id: DownloadId,
        before: Option<DownloadId>,
    ) -> Result<(), EngineError> {
        self.update(Update::Move(id, before)).await
    }

    pub async fn set_limits(&self, limits: Limits) -> Result<(), EngineError> {
        self.update(Update::Limits(limits)).await
    }

    /// Overrides the effective global bandwidth limit for this engine session.
    pub async fn set_temporary_bandwidth(
        &self,
        rate: Option<NonZeroU64>,
    ) -> Result<(), EngineError> {
        self.update(Update::TemporaryBandwidth(rate)).await
    }

    pub async fn set_categories(&self, settings: CategorySettings) -> Result<(), EngineError> {
        self.update(Update::Categories(settings)).await
    }

    /// Triggers a full SHA-1 piece recheck for a torrent download (clears fastresume bitmap).
    pub async fn force_recheck(&self, id: DownloadId) -> Result<(), EngineError> {
        self.update(Update::ForceRecheck(id)).await
    }

    /// Updates the included 0-based file indices (`Download` vs `Skip`) for a torrent download.
    pub async fn set_torrent_files(
        &self,
        id: DownloadId,
        only_files: Vec<usize>,
    ) -> Result<(), EngineError> {
        self.update(Update::SetTorrentFiles(id, only_files)).await
    }

    /// Persists and applies global BitTorrent session settings (ports, DHT, limits, interface, blocklist).
    pub async fn set_torrent_settings(&self, settings: TorrentSettings) -> Result<(), EngineError> {
        self.update(Update::TorrentSettings(settings)).await
    }

    /// Resolves metadata for a `.torrent` file, `.torrent` URL, or magnet URI before adding.
    pub async fn inspect_torrent(
        &self,
        source: TorrentSource,
        initial_peers: Vec<SocketAddr>,
        cancellation: CancellationToken,
    ) -> Result<TorrentInspection, EngineError> {
        let manager = self.request(Command::TorrentManager).await?;
        Ok(manager
            .inspect(&source, initial_peers, &cancellation)
            .await?)
    }

    /// Returns detailed live state (pieces, files, peers, trackers) for a managed torrent, or `None` if not active.
    pub async fn torrent_details(
        &self,
        id: DownloadId,
    ) -> Result<Option<TorrentDetailsSnapshot>, EngineError> {
        let manager = self.request(Command::TorrentManager).await?;
        match manager.details(id).await {
            Ok(details) => Ok(Some(details)),
            Err(TorrentError::NotFound | TorrentError::NotResolved) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Queries aggregate BitTorrent session telemetry (global rates, DHT nodes, listen port).
    pub async fn torrent_telemetry(&self) -> Result<TorrentSessionTelemetry, EngineError> {
        let manager = self.request(Command::TorrentManager).await?;
        Ok(manager.session_telemetry().await)
    }

    /// Packages and begins seeding a local file or folder in the engine's BitTorrent session.
    pub async fn create_and_serve_local_torrent(
        &self,
        source_path: &Path,
        trackers: Vec<String>,
        piece_length: Option<u32>,
    ) -> Result<(Vec<u8>, String, SocketAddr), EngineError> {
        let manager = self.request(Command::TorrentManager).await?;
        Ok(manager
            .create_and_serve_local(source_path, trackers, piece_length)
            .await?)
    }

    /// Inspects an HLS playlist, DASH MPD, or `yt-dlp`-supported media URL without queueing it.
    pub async fn inspect_media(
        &self,
        url: &crate::Url,
        cancellation: &CancellationToken,
    ) -> Result<MediaInspection, EngineError> {
        let (media, sidecars) = self.request(Command::MediaContext).await?;
        let headers = self.resolver.session_headers(url);
        Ok(media
            .inspect(url, &headers, &sidecars, cancellation)
            .await?)
    }

    /// Resolves a hoster/watch URL to an adaptive manifest and inspects it.
    ///
    /// Returns `Ok(None)` when the resolver does not expose a media manifest for
    /// the URL (plain direct links, file hosters, or yt-dlp pages), so callers
    /// can keep their regular preview path.
    pub async fn inspect_media_link(
        &self,
        url: &crate::Url,
        cancellation: &CancellationToken,
    ) -> Result<Option<MediaInspection>, EngineError> {
        if !self.resolver.resolves_media_manifest(url).await? {
            return Ok(None);
        }
        let Some(resolution) = self.resolver.resolve(url, cancellation).await? else {
            return Ok(None);
        };
        let Some(manifest) = resolution.manifest else {
            return Ok(None);
        };
        let (media, sidecars) = self.request(Command::MediaContext).await?;
        let kind = match manifest {
            crate::ManifestKind::Hls => crate::MediaKind::Hls,
        };
        let mut headers = resolution.headers.clone();
        let session_headers = self.resolver.session_headers(&resolution.url);
        for (name, value) in &session_headers {
            if !headers.contains_key(name) {
                headers.insert(name.clone(), value.clone());
            }
        }
        let mut inspection = media
            .inspect_with_kind(
                &resolution.url,
                Some(kind),
                resolution.filename.as_deref(),
                &headers,
                &sidecars,
                cancellation,
            )
            .await?;
        inspection.source_url = url.as_str().to_owned();
        inspection.resolved_url = Some(resolution.url.as_str().to_owned());
        Ok(Some(inspection))
    }

    /// Returns current sidecar availability, consent, versions, and binary paths.
    pub async fn sidecar_status(&self) -> Result<SidecarsStatus, EngineError> {
        let (media, sidecars) = self.request(Command::MediaContext).await?;
        Ok(media.sidecar_status(&sidecars).await)
    }

    /// Returns the persisted sidecar consent/path configuration.
    pub async fn sidecar_settings(&self) -> Result<SidecarSettings, EngineError> {
        let (_, sidecars) = self.request(Command::MediaContext).await?;
        Ok(sidecars)
    }

    /// Persists sidecar consent, auto-update policy, and custom binary paths.
    pub async fn set_sidecar_settings(&self, settings: SidecarSettings) -> Result<(), EngineError> {
        self.update(Update::SidecarSettings(settings)).await
    }

    /// Persists and applies scheduler, post-processing, completion action, sleep inhibition, and watch folder rules.
    pub async fn set_automation_settings(
        &self,
        settings: AutomationSettings,
    ) -> Result<(), EngineError> {
        self.update(Update::AutomationSettings(Box::new(settings.normalized())))
            .await
    }

    /// Cancels an active queue-completion Sleep/Shutdown countdown before execution.
    pub async fn cancel_completion_action(&self) -> Result<(), EngineError> {
        self.update(Update::CancelCompletionAction).await
    }

    /// Immediately scans enabled watch folders for `.torrent`, `.dlc`, and `.txt` imports.
    pub async fn scan_watch_folders_now(&self) -> Result<(), EngineError> {
        self.update(Update::ScanWatchFolders).await
    }

    /// Downloads or updates an optional sidecar binary (requires prior explicit consent).
    pub async fn install_sidecar(
        &self,
        kind: SidecarKind,
        cancellation: &CancellationToken,
    ) -> Result<SidecarBinaryStatus, EngineError> {
        let (media, sidecars) = self.request(Command::MediaContext).await?;
        Ok(media.install_sidecar(kind, &sidecars, cancellation).await?)
    }

    /// Checks and installs `yt-dlp` updates if consent + auto-update are enabled.
    pub async fn maybe_auto_update_ytdlp(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, EngineError> {
        let (media, sidecars) = self.request(Command::MediaContext).await?;
        Ok(media
            .sidecars()
            .maybe_auto_update_ytdlp(&sidecars, media.client(), cancellation)
            .await?)
    }

    /// Stops transfers after saving their checkpoints and releases the queue database.
    pub async fn shutdown(&self) -> Result<(), EngineError> {
        self.request(Command::Shutdown).await
    }

    async fn update(&self, update: Update) -> Result<(), EngineError> {
        self.request(|reply| Command::Update(update, reply)).await
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> Command,
    ) -> Result<T, EngineError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(command(reply))
            .await
            .map_err(|_| EngineError::Stopped)?;
        response.await.map_err(|_| EngineError::Stopped)?
    }
}
