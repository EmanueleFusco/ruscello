use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use iced::{
    Animation, Element, Point, Size, Subscription, Task, clipboard, event,
    futures::{Stream, stream},
    keyboard,
    widget::{operation, scrollable::AbsoluteOffset, text_editor},
    window,
};
use ruscello_api::{
    ApiConfig, ApiController, ApiEvent, ApiHandle, ApiRuntimeUpdate, ApiServer, ApiTheme,
    DEFAULT_LOCAL_PORT, LanStatus, PairingOverview,
};
use ruscello_core::{CategoryId, DownloadId, FileType, PackageId, Source, Status, TorrentSource};
use ruscello_engine::{
    CandidateGroup, EngineEvent, EngineHandle, EngineLog, EngineOptions, EngineSnapshot,
    MediaError, PageAnalysis, QueueCompletionAction, SidecarKind, SidecarSettings, SidecarsStatus,
    TorrentDetailsSnapshot, TorrentFilePriority, TorrentInspection, TorrentSessionTelemetry, Url,
    WatchProcessedBehavior, WeekdayMask,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::{
    actions::{self, Action, Command, Shortcut},
    add::{self, Dialog, Input},
    desktop,
    i18n::Strings,
    preferences::{Appearance, Locale, Preferences, Renderer},
    queue::{self, Queue, StatusFilter},
    settings::{self, ConnectionPreset, Draft, Folder, Number, Page},
    theme,
    updater::{self, PreparedUpdate, UpdateProgress, UpdateStatus},
    view,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DetailTab {
    #[default]
    General,
    Segments,
    Pieces,
    Files,
    Peers,
    Trackers,
    Log,
}

const MOTION_DURATION: Duration = Duration::from_millis(144);
pub(crate) const DETAILS_COLLAPSED_HEIGHT: f32 = 48.0;
const DEFAULT_DETAILS_HEIGHT: f32 = 166.0;
const MIN_DETAILS_HEIGHT: f32 = 110.0;
const MAX_DETAILS_HEIGHT: f32 = 420.0;
const DEFAULT_SIDEBAR_WIDTH: f32 = 192.0;
const MIN_SIDEBAR_WIDTH: f32 = 150.0;
const MAX_SIDEBAR_WIDTH: f32 = 360.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Divider {
    Sidebar,
    Details,
    Column(Column),
}

#[derive(Debug, Clone, Copy)]
struct DragState {
    divider: Divider,
    origin: Point,
    initial: f32,
}

#[derive(Debug, Clone)]
struct RowDragState {
    anchor_row: usize,
    origin: Point,
    start_offset: f32,
    moved: bool,
    base_selection: BTreeSet<DownloadId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutomationTextField {
    CompletionCountdown,
    ScheduleName(usize),
    ScheduleStart(usize),
    ScheduleEnd(usize),
    ArchivePassword,
    ExternalExtractor,
    PostCommand,
    PostTimeout,
    WatchPoll,
    WatchDir(usize),
    WatchCategory(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextTarget {
    AddEditor,
    Search,
    GrabberSearch,
    AddConnections,
    AddChecksum,
    CategoryName,
    CategoryRule,
    CookieSite,
    HosterUsername,
    HosterPassword,
    LanPassword,
    TorrentField(settings::TorrentField),
    SettingNumber(Number),
    SidecarPath(SidecarKind),
    Automation(AutomationTextField),
}

impl TextTarget {
    pub(crate) fn widget_id(self) -> iced::widget::Id {
        match self {
            Self::AddEditor => view::add_id(),
            Self::Search => view::search_id(),
            _ => iced::widget::Id::from(format!("text-target-{self:?}")),
        }
    }

    pub(crate) fn is_secret(self) -> bool {
        matches!(
            self,
            Self::LanPassword
                | Self::HosterPassword
                | Self::Automation(AutomationTextField::ArchivePassword)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextMenuAction {
    Cut,
    Copy,
    Paste,
    SelectAll,
    Clear,
}

impl DetailTab {
    pub(crate) fn allowed(self, is_torrent: bool) -> bool {
        match self {
            Self::General | Self::Log => true,
            Self::Segments => !is_torrent,
            Self::Pieces | Self::Files | Self::Peers | Self::Trackers => is_torrent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Column {
    Size,
    Progress,
    Speed,
    Eta,
    Status,
    Upload,
    Name,
}

impl Column {
    // The discriminants also identify the visibility bits stored in older profiles.
    pub(crate) const ALL: [Self; 6] = [
        Self::Size,
        Self::Progress,
        Self::Status,
        Self::Speed,
        Self::Upload,
        Self::Eta,
    ];

    pub(crate) const COUNT: usize = 7;

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Progress => "progress",
            Self::Speed => "column-download-speed",
            Self::Upload => "column-upload-speed",
            Self::Eta => "eta",
            Self::Status => "status",
        }
    }

    pub(crate) fn default_width(self) -> f32 {
        match self {
            Self::Name => 104.0,
            Self::Size => 76.0,
            Self::Progress => 88.0,
            Self::Speed => 112.0,
            Self::Upload => 106.0,
            Self::Eta => 98.0,
            Self::Status => 122.0,
        }
    }

    pub(crate) fn min_width(self) -> f32 {
        match self {
            Self::Name => self.default_width(),
            Self::Speed | Self::Upload => 95.0,
            _ => 48.0,
        }
    }

    pub(crate) fn max_width(self) -> f32 {
        match self {
            Self::Name => 4096.0,
            _ => 1600.0,
        }
    }

    pub(crate) fn mask(self) -> u8 {
        1 << self as u8
    }
}

#[derive(Clone)]
pub(crate) struct ApiStartup {
    pub(crate) handle: Arc<tokio::sync::Mutex<Option<ApiHandle>>>,
    pub(crate) controller: ApiController,
    pub(crate) lan_status: LanStatus,
    pub(crate) pairing: PairingOverview,
    pub(crate) password_hash: Option<String>,
}

impl std::fmt::Debug for ApiStartup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiStartup")
            .field("local_addr", &self.controller.local_addr())
            .field("lan_status", &self.lan_status)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Message {
    Noop,
    Started(Option<EngineHandle>),
    ApiStarted(Option<Box<ApiStartup>>),
    Api(ApiEvent),
    Snapshot(Option<Box<EngineSnapshot>>),
    Event(EngineEvent),
    DiskSpace(Option<u64>),
    Close,
    Stopped(bool),
    Search(String),
    Status(StatusFilter),
    FileType(Option<FileType>),
    Category(Option<CategoryId>),
    #[cfg(test)]
    Select(DownloadId),
    RowPress(DownloadId),
    ToggleSelect(DownloadId),
    ToggleSelectAll,
    ClearSelection,
    Package(PackageId),
    Scrolled {
        offset: f32,
        height: f32,
    },
    Resize(Size),
    StartResize(Divider),
    HoverDivider(Option<Divider>),
    PointerMoved(Point),
    EndResize,
    ResetDivider(Divider),
    WindowHandle(u64),
    SystemTheme(iced::theme::Mode),
    ToggleDetails,
    Motion(bool),
    AnimationFrame(Instant),
    DetailTab(DetailTab),
    Settings(bool),
    Locale(Locale),
    Appearance(Appearance),
    Saved(bool),
    Dismiss,
    ToggleColumns,
    ToggleColumn(Column),
    OpenAdd,
    CloseAdd,
    Clipboard(Option<String>),
    PasteAddEditor,
    PasteIntoAdd(Option<String>),
    OpenTextMenu(TextTarget),
    CloseTextMenu,
    RunTextMenu(TextMenuAction),
    TextMenuPaste(TextTarget, Option<String>),
    EditAdd(text_editor::Action),
    Files(Vec<PathBuf>),
    FilesLoaded(Vec<Input>),
    PickFiles,
    PickDestination,
    Destination(Option<PathBuf>),
    AddCategory(Option<CategoryId>),
    AddAdvanced,
    AddConnections(String),
    AddBandwidth(String),
    AddChecksum(String),
    StartImmediately(bool),
    Probe(Url, add::Probe),
    Imported(
        PathBuf,
        Result<Vec<ruscello_engine::ImportedPackage>, &'static str>,
    ),
    SelectLink(Url, bool),
    GrabberSearch(String),
    GrabberFilter(Option<ruscello_engine::CandidateGroup>),
    GrabberGroup(ruscello_engine::CandidateGroup),
    DlcFallback(bool),
    BrowserHelper(bool),
    CookieSite(String),
    ImportCookies(ruscello_engine::InstalledBrowser),
    CookiesImported(Option<usize>),
    OpenVerification(DownloadId),
    BrowserResult(Option<&'static str>),
    AnalyzeInBrowser(Url, bool),
    AutoAcceptHosters(bool),
    MonitorClipboard(bool),
    ClipboardTick,
    ClipboardMonitor(Option<String>),
    HosterDomain(String),
    HosterUsername(String),
    HosterPassword(settings::LanPassword),
    SaveHoster,
    RemoveHoster,
    HosterSaved(&'static str),
    TorrentInspected(String, Result<TorrentInspection, String>),
    ToggleTorrentFile(String, usize),
    ToggleAllTorrentFiles(String, bool),
    InspectMedia(Url),
    SelectMediaFormat(Url, String),
    TogglePlaylistItem(Url, usize),
    ToggleAllPlaylistItems(Url, bool),
    ToggleSeasonEpisode(Url, String),
    ToggleAllSeasonEpisodes(Url, bool),
    SubmitAdd,
    Added(bool),
    Modifiers(keyboard::Modifiers),
    Shortcut(Shortcut),
    Menu(DownloadId),
    CloseMenu,
    Hover(Option<DownloadId>),
    RowAction(Action),
    SingleAction(DownloadId, Action),
    DeleteFiles(bool),
    ConfirmRemove,
    CancelRemove,
    PauseAll,
    AlternateSpeed,
    AlternateApplied(bool, bool),
    ActionResult(bool),
    SettingsPage(Page),
    Renderer(Renderer),
    #[cfg(windows)]
    NvidiaProfile(crate::nvidia::Action),
    #[cfg(windows)]
    NvidiaProfileResult(crate::nvidia::Outcome),
    SettingNumber(Number, String),
    ConnectionPreset(ConnectionPreset),
    FuckingFastBatch(bool),
    SaveLimits,
    ChooseFolder(Folder),
    SettingsFolder(Folder, Option<PathBuf>),
    ClearTemporary,
    LanEnabled(bool),
    LanAuth(bool),
    LanAddress(Option<std::net::IpAddr>),
    LanStatusUpdated(Option<LanStatus>),
    LanPassword(settings::LanPassword),
    SaveLanPassword,
    LanPasswordSaved(settings::LanPasswordOutcome),
    CopyLanUrl,
    OpenLanUrl,
    StartPairing,
    CancelPairing,
    ApprovePairing(String),
    RejectPairing(String),
    RevokePairing,
    PairingTick,
    CheckAutomatically(bool),
    CheckUpdates,
    UpdateChecked(UpdateStatus),
    InstallUpdate,
    UpdateProgress(UpdateProgress),
    UpdateStaged(Option<PreparedUpdate>),
    OpenRelease,
    CopyDiagnostics,
    OpenLogs,
    TorrentOption(settings::TorrentOption, bool),
    TorrentField(settings::TorrentField, String),
    SaveTorrentSettings,
    PickBlocklist,
    BlocklistPicked(Option<PathBuf>),
    TorrentSettingsApplied(Result<TorrentSessionTelemetry, &'static str>),
    TorrentDetails(DownloadId, Option<TorrentDetailsSnapshot>),
    SetTorrentFilePriority(DownloadId, usize, bool),
    TorrentFilePriorityUpdated(DownloadId, bool, Option<TorrentDetailsSnapshot>),
    CategoryEdit(settings::CategoryEdit, String),
    CategoryTarget(ruscello_core::CategoryId),
    AddCategoryRule,
    CreateCategory,
    RemoveCategoryRule(usize),
    SetupTray,
    Tray(desktop::Event),
    Incoming(Vec<String>),
    CloseToTray(bool),
    Notifications(bool),
    Autostart(bool),
    AutostartApplied(bool, bool),
    #[cfg(any(windows, target_os = "linux"))]
    RegisterAssociations,
    SidecarConsent(SidecarKind, bool),
    SidecarAutoUpdate(bool),
    SidecarCustomPath(SidecarKind, String),
    PickSidecarPath(SidecarKind),
    SidecarPathPicked(SidecarKind, Option<PathBuf>),
    SaveSidecarSettings,
    SidecarStatusLoaded(Option<SidecarsStatus>),
    InstallSidecar(SidecarKind),
    SidecarInstallResult(SidecarKind, Result<SidecarsStatus, &'static str>),
    SidecarAutoUpdated(Option<SidecarsStatus>),
    Automation(AutomationMsg),
    CancelCompletionCountdown,
}

#[derive(Debug, Clone)]
pub(crate) enum AutomationMsg {
    TogglePreventSleep(bool),
    CompletionActionChanged(QueueCompletionAction),
    CompletionCountdownChanged(String),
    ToggleScheduleEnabled(bool),
    OutsideHoursModeChanged(settings::OutsideHoursMode),
    OutsideHoursSpeedChanged(String),
    AddScheduleRule,
    RemoveScheduleRule(usize),
    ToggleScheduleRuleEnabled(usize, bool),
    ScheduleRuleName(usize, String),
    ScheduleRuleStart(usize, String),
    ScheduleRuleEnd(usize, String),
    ScheduleRuleDay(usize, u8, bool),
    ScheduleRuleModeChanged(usize, settings::ScheduleRuleMode),
    ScheduleRuleSpeedChanged(usize, String),
    ToggleAutoVerifyChecksums(bool),
    ToggleAutoExtract(bool),
    ToggleExtractSubfolder(bool),
    ToggleDeleteArchives(bool),
    ArchivePasswordInput(String),
    AddArchivePassword,
    RemoveArchivePassword(usize),
    ExternalExtractorChanged(String),
    PickExternalExtractor,
    PickedExternalExtractor(Option<PathBuf>),
    PostCommandChanged(String),
    PostTimeoutChanged(String),
    ToggleWatchEnabled(bool),
    WatchPollChanged(String),
    AddWatchRule,
    PickNewWatchRuleDir,
    PickedNewWatchRuleDir(Option<PathBuf>),
    RemoveWatchRule(usize),
    ToggleWatchRuleEnabled(usize, bool),
    WatchRuleDirChanged(usize, String),
    PickWatchRuleDir(usize),
    PickedWatchRuleDir(usize, Option<PathBuf>),
    ToggleWatchRuleTorrents(usize, bool),
    ToggleWatchRuleDlc(usize, bool),
    ToggleWatchRuleTxt(usize, bool),
    WatchRuleCategoryChanged(usize, String),
    WatchRuleBehaviorChanged(usize, WatchProcessedBehavior),
    Save,
    Saved(bool),
    ScanWatchNow,
    WatchScanned(bool),
}

pub(crate) struct App {
    selection_motion: Animation<bool>,
    details_motion: Animation<bool>,
    filter_motion: Animation<bool>,
    hover_motion: Animation<bool>,
    chrome_motion: Animation<bool>,
    frame: Instant,
    window: window::Id,
    engine: Option<EngineHandle>,
    data_dir: Option<PathBuf>,
    api: Option<Arc<tokio::sync::Mutex<Option<ApiHandle>>>>,
    pub(crate) api_control: Option<ApiController>,
    pub(crate) queue: Queue,
    pub(crate) strings: Strings,
    pub(crate) preferences: Preferences,
    config: PathBuf,
    destination: PathBuf,
    pub(crate) disk_space: Option<u64>,
    pub(crate) booting: bool,
    closing: bool,
    draining: bool,
    saving: bool,
    dirty: bool,
    pub(crate) settings: bool,
    pub(crate) detail_tab: DetailTab,
    pub(crate) offset: f32,
    pub(crate) viewport_height: f32,
    pub(crate) window_size: Size,
    cursor: Point,
    dragging: Option<DragState>,
    hovered_divider: Option<Divider>,
    row_drag: Option<RowDragState>,
    pub(crate) text_menu: Option<(TextTarget, Point)>,
    text_selected_all: Option<TextTarget>,
    pub(crate) banner: Option<&'static str>,
    pub(crate) show_columns: bool,
    system_theme: iced::theme::Mode,
    pub(crate) add: Option<Dialog>,
    pub(crate) editor: text_editor::Content,
    pending_probes: VecDeque<Url>,
    probe_tokens: HashMap<Url, CancellationToken>,
    clipboard_seen: Option<String>,
    in_flight: usize,
    inspect_tokens: HashMap<String, CancellationToken>,
    pub(crate) torrent_details: Option<(DownloadId, TorrentDetailsSnapshot)>,
    details_in_flight: bool,
    pub(crate) selection: BTreeSet<DownloadId>,
    modifiers: keyboard::Modifiers,
    pub(crate) menu: Option<Point>,
    pub(crate) hovered: Option<DownloadId>,
    pub(crate) remove: Option<(Vec<DownloadId>, bool)>,
    deferred_inputs: Vec<String>,
    alternate_speed: bool,
    alternate_pending: bool,
    pub(crate) page: Page,
    pub(crate) settings_draft: Draft,
    pub(crate) renderer: Renderer,
    #[cfg(windows)]
    pub(crate) nvidia_profile: crate::nvidia::State,
    #[cfg(windows)]
    pub(crate) nvidia_restart: bool,
    #[cfg(windows)]
    nvidia_busy: bool,
    pub(crate) lan_address: Option<std::net::IpAddr>,
    pub(crate) lan_status: LanStatus,
    pub(crate) lan_password: settings::LanPassword,
    pub(crate) lan_password_hash: Option<String>,
    pub(crate) pairing: PairingOverview,
    pub(crate) hoster_draft: settings::HosterDraft,
    pub(crate) sidecar_draft: settings::SidecarDraft,
    pub(crate) cookie_site: String,
    pub(crate) cookie_importing: bool,
    pub(crate) cookie_count: Option<usize>,
    pub(crate) update_status: UpdateStatus,
    pub(crate) update_progress: Option<UpdateProgress>,
    pub(crate) stopping_for_update: bool,
    staged_update: Option<PreparedUpdate>,
    pub(crate) restart: updater::Restart,
    pub(crate) category_draft: settings::CategoryDraft,
    pub(crate) automation_draft: settings::AutomationDraft,
    default_destination: PathBuf,
    raw_window_id: Option<u64>,
    tray: Option<tray_icon::TrayIcon>,
    tray_events: desktop::Receiver<desktop::Event>,
    ipc_events: desktop::Receiver<Vec<String>>,
}

impl App {
    pub(crate) fn boot(
        preferences: Preferences,
        config: PathBuf,
        database: PathBuf,
        destination: PathBuf,
        restore_failed: bool,
        strings: Strings,
        desktop: desktop::Startup,
    ) -> (Self, Task<Message>) {
        let (window, open) = window::open(window::Settings {
            size: Size::new(1120.0, 720.0),
            min_size: Some(Size::new(950.0, 490.0)),
            icon: window::icon::from_rgba(
                crate::icons::APP_ICON_RGBA.to_vec(),
                crate::icons::APP_ICON_SIZE,
                crate::icons::APP_ICON_SIZE,
            )
            .ok(),
            #[cfg(target_os = "linux")]
            platform_specific: window::settings::PlatformSpecific {
                application_id: desktop::APP_ID.to_owned(),
                ..Default::default()
            },
            exit_on_close_request: false,
            ..window::Settings::default()
        });
        let default_destination = destination;
        let destination = preferences
            .default_folder
            .clone()
            .unwrap_or_else(|| default_destination.clone());
        let mut options = EngineOptions::new(database, destination.clone());
        options.new_profile_limits = Some(ConnectionPreset::balanced_limits());
        options.temporary_directory = preferences.temporary_folder.clone();
        options.data_dir = options.database.parent().map(Path::to_path_buf);
        options.browser = options
            .data_dir
            .clone()
            .and_then(|directory| ruscello_engine::BrowserOptions::installed(directory).ok());
        options.browser_enabled = preferences.browser_helper;
        options.resolver =
            ruscello_engine::Resolver::new(config.parent().map(|parent| parent.join("recipes")))
                .ok();
        if let Some(torrent) = preferences.torrent.to_settings() {
            options.torrent = torrent;
        }
        options.sidecars = preferences.sidecars.clone();
        let data_dir = options.data_dir.clone();
        let sidecar_draft = settings::SidecarDraft::from_settings(&preferences.sidecars);
        let app = Self {
            selection_motion: view_animation(true),
            details_motion: view_animation(preferences.details),
            filter_motion: view_animation(true),
            hover_motion: view_animation(false),
            chrome_motion: view_animation(true),
            frame: Instant::now(),
            window,
            engine: None,
            data_dir,
            api: None,
            api_control: None,
            queue: Queue::with_collapsed_packages(preferences.collapsed_packages.clone()),
            strings,
            renderer: preferences.renderer,
            #[cfg(windows)]
            nvidia_profile: crate::nvidia::State::Checking,
            #[cfg(windows)]
            nvidia_restart: false,
            #[cfg(windows)]
            nvidia_busy: false,
            preferences,
            config,
            destination,
            disk_space: None,
            booting: true,
            closing: false,
            draining: false,
            saving: false,
            dirty: false,
            settings: false,
            detail_tab: DetailTab::General,
            offset: 0.0,
            viewport_height: 720.0,
            window_size: Size::new(1120.0, 720.0),
            cursor: Point::ORIGIN,
            dragging: None,
            hovered_divider: None,
            row_drag: None,
            text_menu: None,
            text_selected_all: None,
            banner: restore_failed.then_some("restore-failed"),
            show_columns: false,
            system_theme: iced::theme::Mode::default(),
            add: None,
            editor: text_editor::Content::new(),
            pending_probes: VecDeque::new(),
            probe_tokens: HashMap::new(),
            clipboard_seen: None,
            in_flight: 0,
            inspect_tokens: HashMap::new(),
            torrent_details: None,
            details_in_flight: false,
            selection: BTreeSet::new(),
            modifiers: keyboard::Modifiers::default(),
            menu: None,
            hovered: None,
            remove: None,
            deferred_inputs: Vec::new(),
            alternate_speed: false,
            alternate_pending: false,
            page: Page::General,
            settings_draft: Draft::default(),
            lan_address: None,
            lan_status: LanStatus::Disabled,
            lan_password: settings::LanPassword(String::new()),
            lan_password_hash: None,
            pairing: PairingOverview::default(),
            hoster_draft: settings::HosterDraft::default(),
            sidecar_draft,
            cookie_site: String::new(),
            cookie_importing: false,
            cookie_count: None,
            update_status: UpdateStatus::Idle,
            update_progress: None,
            stopping_for_update: false,
            staged_update: None,
            restart: updater::Restart::default(),
            category_draft: settings::CategoryDraft::default(),
            automation_draft: settings::AutomationDraft::default(),
            default_destination,
            raw_window_id: None,
            tray: None,
            tray_events: desktop.tray,
            ipc_events: desktop.ipc,
        };
        let start = Task::perform(
            async {
                EngineHandle::start(options)
                    .await
                    .inspect_err(|error| tracing::debug!(%error, "Could not start the queue"))
                    .ok()
            },
            Message::Started,
        );
        (
            app,
            Task::batch([
                open.map(|_| Message::SetupTray),
                start,
                iced::system::theme().map(Message::SystemTheme),
                Task::done(Message::Incoming(desktop.inputs)),
            ]),
        )
    }

    pub(crate) fn title(&self, _: window::Id) -> String {
        self.strings.get("app-name")
    }

    pub(crate) fn is_dark(&self) -> bool {
        matches!(
            (self.preferences.appearance, self.system_theme),
            (Appearance::Dark, _) | (Appearance::System, iced::theme::Mode::Dark)
        )
    }

    pub(crate) fn theme(&self, _: window::Id) -> Option<iced::Theme> {
        let appearance = if self.is_dark() {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        theme::theme(appearance)
    }

    pub(crate) fn subscription(&self) -> Subscription<Message> {
        let engine = self
            .engine
            .as_ref()
            .map_or_else(Subscription::none, |engine| {
                Subscription::run_with(
                    QueueSubscription {
                        window: self.window,
                        engine: engine.clone(),
                    },
                    queue_events,
                )
            });
        let api = self
            .api_control
            .as_ref()
            .map_or_else(Subscription::none, |control| {
                Subscription::run_with(
                    ApiSubscription {
                        window: self.window,
                        control: control.clone(),
                    },
                    api_events,
                )
            });
        Subscription::batch([
            engine,
            api,
            if self.pairing.window_active {
                iced::time::every(Duration::from_secs(1)).map(|_| Message::PairingTick)
            } else {
                Subscription::none()
            },
            if self.preferences.monitor_clipboard {
                iced::time::every(Duration::from_secs(2)).map(|_| Message::ClipboardTick)
            } else {
                Subscription::none()
            },
            if self.preferences.motion
                && (self.selection_motion.is_animating(self.frame)
                    || self.details_motion.is_animating(self.frame)
                    || self.filter_motion.is_animating(self.frame)
                    || self.hover_motion.is_animating(self.frame)
                    || self.chrome_motion.is_animating(self.frame))
            {
                iced::time::every(Duration::from_millis(16)).map(Message::AnimationFrame)
            } else {
                Subscription::none()
            },
            window::close_requests().map(|_| Message::Close),
            window::resize_events().map(|(_, size)| Message::Resize(size)),
            iced::system::theme_changes().map(Message::SystemTheme),
            event::listen_with(actions::event),
            Subscription::run_with(
                DesktopSubscription(self.window, self.tray_events.clone()),
                tray_events,
            ),
            Subscription::run_with(
                DesktopSubscription(self.window, self.ipc_events.clone()),
                ipc_events,
            ),
        ])
    }

    pub(crate) fn update(&mut self, message: Message) -> Task<Message> {
        let selection = (self.detail_tab, self.page);
        let filters = (self.queue.status, self.queue.file_type, self.queue.category);
        let chrome = (
            self.show_columns,
            self.menu,
            self.banner,
            self.settings,
            self.add.is_some(),
            self.add.as_ref().is_some_and(|dialog| dialog.advanced),
            self.remove.is_some(),
        );
        let hovered = self.hovered;
        let details = self.preferences.details;
        let task = self.handle(message);
        let mut advance = false;
        if selection != (self.detail_tab, self.page) {
            advance = true;
            self.frame = self.frame.max(Instant::now());
            self.selection_motion = view_animation(false).go(true, self.frame);
        }
        if filters != (self.queue.status, self.queue.file_type, self.queue.category) {
            if !advance {
                self.frame = self.frame.max(Instant::now());
                advance = true;
            }
            self.filter_motion = view_animation(false).go(true, self.frame);
        }
        let next_chrome = (
            self.show_columns,
            self.menu,
            self.banner,
            self.settings,
            self.add.is_some(),
            self.add.as_ref().is_some_and(|dialog| dialog.advanced),
            self.remove.is_some(),
        );
        if chrome != next_chrome {
            if !advance {
                self.frame = self.frame.max(Instant::now());
                advance = true;
            }
            self.chrome_motion = view_animation(false).go(true, self.frame);
        }
        if hovered != self.hovered {
            if !advance {
                self.frame = self.frame.max(Instant::now());
                advance = true;
            }
            self.hover_motion.go_mut(self.hovered.is_some(), self.frame);
        }
        if details != self.preferences.details {
            if !advance {
                self.frame = self.frame.max(Instant::now());
            }
            self.details_motion
                .go_mut(self.preferences.details, self.frame);
        }
        task
    }

    pub(crate) fn selection_opacity(&self) -> f32 {
        if self.preferences.motion {
            self.selection_motion.interpolate(0.65, 1.0, self.frame)
        } else {
            1.0
        }
    }

    pub(crate) fn filter_opacity(&self) -> f32 {
        if self.preferences.motion {
            self.filter_motion.interpolate(0.65, 1.0, self.frame)
        } else {
            1.0
        }
    }

    pub(crate) fn chrome_opacity(&self) -> f32 {
        if self.preferences.motion {
            self.chrome_motion.interpolate(0.35, 1.0, self.frame)
        } else {
            1.0
        }
    }

    pub(crate) fn hover_opacity(&self) -> f32 {
        if self.preferences.motion {
            self.hover_motion.interpolate(0.45, 1.0, self.frame)
        } else if self.hovered.is_some() {
            1.0
        } else {
            0.0
        }
    }

    pub(crate) fn sidebar_width(&self) -> f32 {
        let max = (self.window_size.width - 700.0).clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
        self.preferences
            .sidebar_width
            .unwrap_or(DEFAULT_SIDEBAR_WIDTH)
            .clamp(MIN_SIDEBAR_WIDTH, max)
    }

    pub(crate) fn expanded_details_height(&self) -> f32 {
        let max = (self.window_size.height - 290.0).clamp(MIN_DETAILS_HEIGHT, MAX_DETAILS_HEIGHT);
        self.preferences
            .details_height
            .unwrap_or(DEFAULT_DETAILS_HEIGHT)
            .clamp(MIN_DETAILS_HEIGHT, max)
    }

    pub(crate) fn divider_state(&self, divider: Divider) -> (bool, bool) {
        (
            self.hovered_divider == Some(divider),
            self.dragging.is_some_and(|drag| drag.divider == divider),
        )
    }

    pub(crate) fn details_height(&self) -> f32 {
        DETAILS_COLLAPSED_HEIGHT
            + (self.expanded_details_height() - DETAILS_COLLAPSED_HEIGHT) * self.details_progress()
    }

    pub(crate) fn details_tabs_opacity(&self) -> f32 {
        // Finish fading before the shrinking panel starts clipping the tabs.
        ((self.details_progress() - 0.12) / 0.88).clamp(0.0, 1.0)
    }

    fn details_progress(&self) -> f32 {
        if self.preferences.motion {
            self.details_motion.interpolate(0.0, 1.0, self.frame)
        } else if self.preferences.details {
            1.0
        } else {
            0.0
        }
    }

    fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Noop => {}
            Message::AnimationFrame(now) => self.frame = self.frame.max(now),
            Message::Motion(enabled) => {
                self.preferences.motion = enabled;
                self.selection_motion = view_animation(true);
                self.details_motion = view_animation(self.preferences.details);
                self.filter_motion = view_animation(true);
                self.hover_motion = view_animation(self.hovered.is_some());
                self.chrome_motion = view_animation(true);
                return self.save_preferences();
            }
            Message::Started(engine) => {
                self.engine = engine;
                if self.engine.is_none() {
                    self.booting = false;
                    self.banner = Some("startup-failed");
                }
                return if self.closing && !self.booting {
                    self.finish_close()
                } else {
                    let check = if self.preferences.check_updates && !self.closing {
                        self.update_settings(Message::CheckUpdates)
                    } else {
                        Task::none()
                    };
                    let auto_update = self.maybe_auto_update_ytdlp();
                    let start_api = self.start_api();
                    Task::batch([
                        self.check_disk(),
                        check,
                        self.run_probes(),
                        self.refresh_sidecar_status(),
                        auto_update,
                        start_api,
                    ])
                };
            }
            Message::ApiStarted(Some(startup)) => {
                self.api = Some(startup.handle);
                self.api_control = Some(startup.controller);
                self.lan_status = startup.lan_status;
                self.pairing = startup.pairing;
                self.lan_password_hash = startup.password_hash;
                if let LanStatus::Active {
                    bind_addr: _,
                    display_url: _,
                } = &self.lan_status
                {
                    return Task::perform(settings::lan_address(), Message::LanAddress);
                }
            }
            Message::ApiStarted(None) => {}
            Message::Api(event) => match event {
                ApiEvent::LanStatusChanged(status) => self.lan_status = status,
                ApiEvent::PairingChanged(overview) => self.pairing = overview,
                ApiEvent::AlternateSpeedChanged(rate) => self.alternate_speed = rate.is_some(),
                ApiEvent::QueueRequested { .. } => {}
                ApiEvent::AnalyzePage { url, .. } => {
                    return self.update(Message::Incoming(vec![url]));
                }
            },
            Message::Snapshot(snapshot) => {
                self.booting = false;
                if let Some(snapshot) = snapshot {
                    self.alternate_speed = snapshot.temporary_bandwidth.is_some();
                    if self.preferences.sidecars == SidecarSettings::default()
                        && snapshot.sidecars != SidecarSettings::default()
                    {
                        self.preferences.sidecars = snapshot.sidecars.clone();
                        self.sidecar_draft =
                            settings::SidecarDraft::from_settings(&snapshot.sidecars);
                    }
                    self.queue.replace(*snapshot);
                    if !self.settings || self.page != Page::Automation {
                        self.automation_draft =
                            settings::AutomationDraft::from_settings(&self.queue.automation);
                    }
                    self.selection
                        .retain(|id| self.queue.downloads.contains_key(id));
                    if self.selection.is_empty() {
                        self.menu = None;
                    }
                    if self
                        .torrent_details
                        .as_ref()
                        .is_some_and(|(id, _)| self.queue.selected != Some(*id))
                    {
                        self.torrent_details = None;
                    }
                    if self.closing {
                        return self.finish_close();
                    }
                    let details = if self.preferences.details && self.selected_is_torrent() {
                        self.refresh_torrent_details()
                    } else {
                        Task::none()
                    };
                    let scroll = if self.offset >= self.queue.rows.len() as f32 * queue::ROW_HEIGHT
                    {
                        self.reset_scroll()
                    } else {
                        Task::none()
                    };
                    return Task::batch([details, scroll]);
                } else {
                    self.banner = Some("queue-unavailable");
                    if self.closing {
                        return self.finish_close();
                    }
                }
            }
            Message::Event(EngineEvent::Progress(updates)) => {
                self.queue.progress(updates, Instant::now())
            }
            Message::Event(EngineEvent::TorrentProgress(updates)) => {
                self.queue.torrent_progress(updates);
                if self.preferences.details && self.selected_is_torrent() && !self.details_in_flight
                {
                    return self.refresh_torrent_details();
                }
            }
            Message::Event(EngineEvent::TorrentTelemetry(telemetry)) => {
                self.queue.torrent_telemetry(telemetry);
            }
            Message::Event(EngineEvent::Log {
                id: Some(id),
                message: EngineLog::VerificationRequired,
            }) => {
                self.queue.log(id, EngineLog::VerificationRequired);
                if self.preferences.notifications {
                    let title = self.strings.get("waiting-user");
                    let body = self
                        .queue
                        .downloads
                        .get(&id)
                        .map_or_else(|| self.strings.get("app-name"), queue::display_name);
                    return Task::future(desktop::notify(title, body));
                }
            }
            Message::Event(EngineEvent::Log {
                id: Some(id),
                message,
            }) => {
                if matches!(message, EngineLog::MediaWarning(_)) {
                    self.banner = Some(view::log_key(message));
                }
                self.queue.log(id, message)
            }
            Message::Event(EngineEvent::Log { id: None, message }) => {
                self.banner = Some(view::log_key(message))
            }
            Message::Event(EngineEvent::StatusChanged { id, status }) => {
                if status != Status::PostProcessing {
                    self.queue.post_processing.remove(&id);
                }
                let notice = if self.preferences.notifications
                    && matches!(status, Status::Completed | Status::Failed { .. })
                {
                    let title = self.strings.get(i18n_status_key(status));
                    let body = self
                        .queue
                        .downloads
                        .get(&id)
                        .map_or_else(|| self.strings.get("app-name"), queue::display_name);
                    Task::future(desktop::notify(title, body))
                } else {
                    Task::none()
                };
                return Task::batch([notice, self.check_disk()]);
            }
            Message::Event(EngineEvent::AutomationUpdated(automation)) => {
                self.queue.automation = *automation;
                if !self.settings || self.page != Page::Automation {
                    self.automation_draft =
                        settings::AutomationDraft::from_settings(&self.queue.automation);
                }
            }
            Message::Event(EngineEvent::ScheduleChanged(decision)) => {
                self.queue.schedule = decision;
            }
            Message::Event(EngineEvent::PostProcessing { id, stage }) => {
                self.queue.post_processing.insert(id, stage);
            }
            Message::Event(EngineEvent::CompletionCountdown {
                action,
                remaining_secs,
            }) => {
                self.queue.completion_countdown = Some((action, remaining_secs));
            }
            Message::Event(EngineEvent::CompletionCountdownCancelled) => {
                self.queue.completion_countdown = None;
            }
            Message::Event(EngineEvent::QueueCompleted { action }) => {
                self.queue.completion_countdown = None;
                if self.preferences.notifications && action == QueueCompletionAction::Notify {
                    return Task::future(desktop::notify(
                        self.strings.get("completion-notify-title"),
                        self.strings.get("completion-notify-body"),
                    ));
                }
            }
            Message::Event(EngineEvent::Removed(id)) => {
                self.queue.post_processing.remove(&id);
                return self.check_disk();
            }
            Message::Event(_) => {}
            Message::DiskSpace(bytes) => self.disk_space = bytes,
            Message::Close => {
                if self.preferences.close_to_tray && self.tray.is_some() {
                    return window::set_mode(self.window, window::Mode::Hidden);
                }
                return self.quit();
            }
            Message::Tray(desktop::Event::Quit) => return self.quit(),
            Message::Tray(desktop::Event::Show) => return self.show_window(),
            Message::Tray(desktop::Event::PauseAll) => return self.interaction(Message::PauseAll),
            Message::SetupTray => {
                self.tray = desktop::tray(&self.strings)
                    .inspect_err(|_| tracing::debug!("System tray unavailable"))
                    .ok();
                return window::raw_id::<Message>(self.window).map(Message::WindowHandle);
            }
            Message::Incoming(inputs) => {
                if self.add.as_ref().is_some_and(|dialog| dialog.submitting) {
                    self.deferred_inputs.extend(inputs);
                    return self.show_window();
                }
                if !inputs.is_empty() {
                    self.settings = false;
                    let dialog = self.add.get_or_insert_with(Dialog::default);
                    if !dialog.text.is_empty() {
                        dialog.text.push('\n');
                    }
                    dialog.text.push_str(&inputs.join("\n"));
                    self.editor = text_editor::Content::with_text(&dialog.text);
                    return Task::batch([self.refresh_add(), self.show_window()]);
                }
                return self.show_window();
            }
            Message::CloseToTray(enabled) => {
                if enabled && self.tray.is_none() {
                    self.banner = Some("tray-unavailable");
                    return Task::none();
                }
                self.preferences.close_to_tray = enabled;
                return self.save_preferences();
            }
            Message::Notifications(enabled) => {
                self.preferences.notifications = enabled;
                return self.save_preferences();
            }
            Message::Autostart(enabled) => {
                return Task::perform(desktop::autostart(enabled), move |success| {
                    Message::AutostartApplied(enabled, success)
                });
            }
            Message::AutostartApplied(enabled, success) => {
                if success {
                    self.preferences.autostart = enabled;
                    return self.save_preferences();
                }
                self.banner = Some("action-failed");
            }
            #[cfg(any(windows, target_os = "linux"))]
            Message::RegisterAssociations => {
                return Task::perform(desktop::associations(), Message::ActionResult);
            }
            Message::Stopped(saved) => {
                self.draining = false;
                self.engine = None;
                let update = self.staged_update.take();
                self.stopping_for_update = false;
                if saved {
                    *self
                        .restart
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = update;
                    return iced::exit();
                }
                self.closing = false;
                self.banner = Some(if update.is_some() {
                    "update-checkpoint-error"
                } else {
                    "shutdown-failed"
                });
                if update.is_none() {
                    return self.show_window();
                }
            }
            Message::Search(value) => {
                self.queue.search = value;
                return self.filter_changed();
            }
            Message::Status(status) => {
                self.queue.status = status;
                return self.filter_changed();
            }
            Message::FileType(file_type) => {
                self.queue.file_type = file_type;
                return self.filter_changed();
            }
            Message::Category(category) => {
                self.queue.category = category;
                return self.filter_changed();
            }
            #[cfg(test)]
            Message::Select(id) => {
                self.select(id);
                return self.sync_details_after_selection();
            }
            Message::RowPress(id) => {
                self.text_menu = None;
                let base_selection = if self.modifiers.command() || self.modifiers.control() {
                    self.selection.clone()
                } else {
                    BTreeSet::new()
                };
                if let Some(anchor_row) =
                    self.queue.rows.iter().position(
                        |row| matches!(row, queue::ListRow::Download(item) if *item == id),
                    )
                {
                    self.row_drag = Some(RowDragState {
                        anchor_row,
                        origin: self.cursor,
                        start_offset: self.offset,
                        moved: false,
                        base_selection,
                    });
                }
                self.select(id);
                return self.sync_details_after_selection();
            }
            Message::ToggleSelect(id) => {
                self.menu = None;
                self.text_menu = None;
                self.row_drag = None;
                if !self.selection.remove(&id) {
                    self.selection.insert(id);
                    self.queue.selected = Some(id);
                } else if self.queue.selected == Some(id) {
                    self.queue.selected = self.selection.iter().next().copied();
                }
                return self.sync_details_after_selection();
            }
            Message::ToggleSelectAll => {
                self.menu = None;
                self.text_menu = None;
                self.row_drag = None;
                if self.all_visible_selected() {
                    self.selection.clear();
                    self.queue.selected = None;
                } else {
                    self.select_all_visible();
                }
                return self.sync_details_after_selection();
            }
            Message::ClearSelection => {
                self.menu = None;
                self.text_menu = None;
                self.row_drag = None;
                self.selection.clear();
                self.queue.selected = None;
                return self.sync_details_after_selection();
            }
            Message::Package(id) => {
                self.row_drag = None;
                if !self.queue.collapsed.remove(&id) {
                    self.queue.collapsed.insert(id);
                }
                self.queue.rebuild();
                self.preferences.collapsed_packages = self.queue.collapsed.clone();
                return self.save_preferences();
            }
            Message::Scrolled { offset, height } => {
                self.offset = offset;
                self.viewport_height = height;
                if self.row_drag.is_some() {
                    self.update_row_drag();
                }
            }
            Message::Resize(size) => {
                self.window_size = size;
                self.viewport_height = size.height;
                self.text_menu = None;
                self.menu = None;
            }
            Message::HoverDivider(divider) => self.hovered_divider = divider,
            Message::StartResize(divider) => {
                self.text_menu = None;
                self.row_drag = None;
                let initial = match divider {
                    Divider::Sidebar => self.sidebar_width(),
                    Divider::Details => self.expanded_details_height(),
                    Divider::Column(column) => view::column_width(self, column),
                };
                self.dragging = Some(DragState {
                    divider,
                    origin: self.cursor,
                    initial,
                });
            }
            Message::PointerMoved(position) => {
                self.cursor = position;
                if let Some(drag) = self.dragging {
                    match drag.divider {
                        Divider::Sidebar => {
                            let max = (self.window_size.width - 700.0)
                                .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
                            let width = (drag.initial + (position.x - drag.origin.x))
                                .clamp(MIN_SIDEBAR_WIDTH, max);
                            self.preferences.sidebar_width = Some(width);
                        }
                        Divider::Details => {
                            let max = (self.window_size.height - 290.0)
                                .clamp(MIN_DETAILS_HEIGHT, MAX_DETAILS_HEIGHT);
                            let height = (drag.initial - (position.y - drag.origin.y))
                                .clamp(MIN_DETAILS_HEIGHT, max);
                            self.preferences.details_height = Some(height);
                        }
                        Divider::Column(column) => {
                            let delta = position.x - drag.origin.x;
                            let name_index = Column::Name as usize;
                            if delta != 0.0
                                && column != Column::Name
                                && self.preferences.column_widths[name_index].is_none()
                            {
                                self.preferences.column_widths[name_index] =
                                    Some(view::column_width(self, Column::Name));
                            }
                            let width = (drag.initial + delta)
                                .clamp(column.min_width(), column.max_width());
                            self.preferences.column_widths[column as usize] = Some(width);
                        }
                    }
                } else if self.row_drag.is_some() {
                    self.update_row_drag();
                }
            }
            Message::EndResize => {
                let finished_row_drag = self.row_drag.take().is_some_and(|drag| drag.moved);
                if self.dragging.take().is_some() {
                    return self.save_preferences();
                }
                if finished_row_drag {
                    return self.sync_details_after_selection();
                }
            }
            Message::ResetDivider(divider) => {
                match divider {
                    Divider::Sidebar => self.preferences.sidebar_width = None,
                    Divider::Details => self.preferences.details_height = None,
                    Divider::Column(column) => {
                        self.preferences.column_widths[column as usize] = None
                    }
                }
                return self.save_preferences();
            }
            Message::WindowHandle(raw_id) => {
                self.raw_window_id = Some(raw_id);
                desktop::apply_window_theme(raw_id, self.is_dark());
                #[cfg(target_os = "macos")]
                if let Some(marker) = std::env::var_os(updater::STARTUP_MARKER) {
                    return Task::future(updater::confirm_startup(PathBuf::from(marker))).discard();
                }
            }
            Message::SystemTheme(mode) => {
                self.system_theme = mode;
                if let Some(raw_id) = self.raw_window_id {
                    desktop::apply_window_theme(raw_id, self.is_dark());
                }
            }
            Message::ToggleDetails => {
                self.preferences.details = !self.preferences.details;
                let refresh = if self.preferences.details && self.selected_is_torrent() {
                    self.refresh_torrent_details()
                } else {
                    Task::none()
                };
                return Task::batch([self.save_preferences(), refresh]);
            }
            Message::DetailTab(tab) => {
                self.detail_tab = tab;
                if self.preferences.details && self.selected_is_torrent() {
                    return self.refresh_torrent_details();
                }
            }
            Message::Settings(open) => {
                self.settings = open;
                self.text_menu = None;
                self.row_drag = None;
                if !open {
                    self.hoster_draft.password.0.clear();
                }
                if open {
                    self.settings_draft = Draft::new(
                        self.queue.limits,
                        self.preferences.alternate_bandwidth,
                        self.preferences.lan_port,
                    );
                    self.automation_draft =
                        settings::AutomationDraft::from_settings(&self.queue.automation);
                    #[cfg(windows)]
                    if self.page == Page::General {
                        return Task::batch([self.reset_scroll(), self.read_nvidia_profile()]);
                    }
                }
                return self.reset_scroll();
            }
            Message::Locale(locale) => {
                self.preferences.locale = locale;
                self.strings.set_locale(locale);
                if self.tray.is_some()
                    && let Ok(tray) = desktop::tray(&self.strings)
                {
                    self.tray = Some(tray);
                }
                return Task::batch([self.save_preferences(), self.sync_api()]);
            }
            Message::Appearance(appearance) => {
                self.preferences.appearance = appearance;
                if let Some(raw_id) = self.raw_window_id {
                    desktop::apply_window_theme(raw_id, self.is_dark());
                }
                return Task::batch([self.save_preferences(), self.sync_api()]);
            }
            Message::Saved(saved) => {
                self.saving = false;
                if !saved {
                    self.banner = Some("save-failed");
                }
                if self.dirty {
                    return self.save_preferences();
                }
                if self.closing {
                    return self.finish_close();
                }
            }
            Message::Dismiss => self.banner = None,
            Message::ToggleColumns => self.show_columns = !self.show_columns,
            Message::ToggleColumn(column) => {
                self.preferences.columns ^= column.mask();
                return self.save_preferences();
            }
            message => return self.interaction(message),
        }
        Task::none()
    }

    fn interaction(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::OpenAdd => {
                self.settings = false;
                self.menu = None;
                self.text_menu = None;
                self.row_drag = None;
                self.add.get_or_insert_with(Dialog::default);
                return Task::batch([
                    clipboard::read().map(Message::Clipboard),
                    operation::focus(view::add_id()),
                ]);
            }
            Message::CloseAdd => {
                if self.add.as_ref().is_some_and(|dialog| dialog.submitting) {
                    return Task::none();
                }
                self.add = None;
                self.text_menu = None;
                self.text_selected_all = None;
                self.editor = text_editor::Content::new();
                self.pending_probes.clear();
                for token in self.probe_tokens.values() {
                    token.cancel();
                }
                for token in self.inspect_tokens.drain().map(|(_, token)| token) {
                    token.cancel();
                }
            }
            Message::Clipboard(Some(value)) => {
                if let Some(dialog) = &mut self.add
                    && dialog.text.is_empty()
                    && add::parse(&value).iter().any(|input| {
                        matches!(input, Input::Http(_) | Input::Ftp(_) | Input::Torrent(_))
                    })
                {
                    self.editor = text_editor::Content::with_text(&value);
                    dialog.text = value;
                    return self.refresh_add();
                }
            }
            Message::PasteAddEditor => {
                return clipboard::read().map(Message::PasteIntoAdd);
            }
            Message::PasteIntoAdd(Some(value)) => {
                return self.paste_into_target(TextTarget::AddEditor, value);
            }
            Message::PasteIntoAdd(None) => {}
            Message::OpenTextMenu(target) => {
                self.menu = None;
                let pos = self.clamp_text_menu_pos(self.cursor);
                self.text_menu = Some((target, pos));
                return operation::focus(target.widget_id());
            }
            Message::CloseTextMenu => {
                self.text_menu = None;
            }
            Message::RunTextMenu(action) => {
                return self.run_text_menu(action);
            }
            Message::TextMenuPaste(target, Some(value)) => {
                return self.paste_into_target(target, value);
            }
            Message::TextMenuPaste(_, None) => {}
            Message::EditAdd(action) => {
                if let Some(dialog) = &mut self.add {
                    let edited = action.is_edit();
                    self.editor.perform(action);
                    if edited {
                        self.text_selected_all = None;
                        dialog.text = self.editor.text();
                        return self.refresh_add();
                    }
                }
            }
            Message::Files(paths) => {
                if paths.is_empty() {
                    return Task::none();
                }
                if self.add.as_ref().is_some_and(|dialog| dialog.submitting) {
                    self.deferred_inputs.extend(
                        paths
                            .iter()
                            .map(|path| crate::instance::normalize(path.as_os_str())),
                    );
                    return Task::none();
                }
                self.settings = false;
                self.add.get_or_insert_with(Dialog::default);
                return Task::perform(add::load_files(paths), Message::FilesLoaded);
            }
            Message::FilesLoaded(inputs) => {
                if let Some(dialog) = &mut self.add {
                    if dialog.submitting {
                        self.deferred_inputs.extend(inputs.iter().map(Input::label));
                        return Task::none();
                    }
                    dialog.files.extend(inputs);
                    return self.refresh_add();
                }
            }
            Message::PickFiles => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .add_filter(
                                "Torrent / DLC / TXT / URL / Metalink / M3U",
                                &[
                                    "torrent", "dlc", "txt", "url", "metalink", "meta4", "m3u",
                                    "m3u8",
                                ],
                            )
                            .pick_files()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|file| file.path().to_path_buf())
                            .collect()
                    },
                    Message::Files,
                );
            }
            Message::PickDestination => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .pick_folder()
                            .await
                            .map(|folder| folder.path().to_path_buf())
                    },
                    Message::Destination,
                );
            }
            Message::Destination(path) => {
                if let (Some(dialog), Some(path)) = (&mut self.add, path) {
                    dialog.destination = Some(path);
                }
            }
            Message::AddCategory(category) => {
                if let Some(dialog) = &mut self.add {
                    dialog.category = category;
                }
            }
            Message::AddAdvanced => {
                if let Some(dialog) = &mut self.add {
                    dialog.advanced = !dialog.advanced;
                }
            }
            Message::AddConnections(value) => {
                if let Some(dialog) = &mut self.add {
                    dialog.connections = value;
                }
            }
            Message::AddBandwidth(value) => {
                if let Some(dialog) = &mut self.add {
                    dialog.bandwidth = value;
                }
            }
            Message::AddChecksum(value) => {
                if let Some(dialog) = &mut self.add {
                    dialog.checksum = value;
                }
            }
            Message::StartImmediately(start) => {
                if let Some(dialog) = &mut self.add {
                    dialog.paused = !start;
                }
            }
            Message::Probe(url, preview) => {
                self.in_flight = self.in_flight.saturating_sub(1);
                let active = self
                    .probe_tokens
                    .remove(&url)
                    .is_some_and(|token| !token.is_cancelled());
                if active && let Some(dialog) = &mut self.add {
                    dialog.set_probe(url, preview);
                }
                let probes = self.run_probes();
                let automatic = self.auto_accept_hosters();
                return Task::batch([probes, automatic]);
            }
            Message::Imported(path, result) => {
                if let Some(dialog) = &mut self.add {
                    dialog.set_import(path, result);
                }
            }
            Message::SelectLink(url, selected) => {
                if let Some(dialog) = &mut self.add {
                    if selected {
                        dialog.selected_links.insert(url);
                    } else {
                        dialog.selected_links.remove(&url);
                    }
                }
            }
            Message::GrabberSearch(value) => {
                if let Some(dialog) = &mut self.add {
                    dialog.grabber_search = value;
                }
            }
            Message::GrabberFilter(filter) => {
                if let Some(dialog) = &mut self.add {
                    dialog.grabber_filter = filter;
                }
            }
            Message::GrabberGroup(group) => {
                if let Some(dialog) = &mut self.add
                    && !dialog.collapsed_groups.remove(&group)
                {
                    dialog.collapsed_groups.insert(group);
                }
            }
            Message::DlcFallback(enabled) => {
                self.preferences.dlc_fallback = enabled;
                return self.save_preferences();
            }
            Message::BrowserHelper(enabled) => {
                self.preferences.browser_helper = enabled;
                if let Some(engine) = &self.engine {
                    engine.enable_browser_helper(enabled);
                }
                return self.save_preferences();
            }
            Message::CookieSite(site) => {
                self.cookie_site = site;
                self.cookie_count = None;
            }
            Message::ImportCookies(browser) => {
                if self.cookie_importing || !self.preferences.browser_helper {
                    return Task::none();
                }
                let site = self.cookie_site.trim();
                let url = if site.contains("://") {
                    Url::parse(site)
                } else {
                    Url::parse(&format!("https://{site}"))
                };
                let Ok(url) = url else {
                    self.banner = Some("cookie-site-invalid");
                    return Task::none();
                };
                let Some(engine) = self.engine.clone() else {
                    return Task::none();
                };
                self.cookie_count = None;
                self.cookie_importing = true;
                return Task::perform(
                    async move { engine.import_browser_cookies(browser, &url).await.ok() },
                    Message::CookiesImported,
                );
            }
            Message::CookiesImported(count) => {
                self.cookie_importing = false;
                self.cookie_count = count;
                if count.is_none() {
                    self.banner = Some("browser-unavailable");
                }
            }
            Message::OpenVerification(id) => {
                self.menu = None;
                if !self.preferences.browser_helper {
                    self.banner = Some("browser-disabled");
                    return Task::none();
                }
                if let Some(engine) = self.engine.clone() {
                    let locale = self.browser_locale();
                    return Task::perform(
                        async move {
                            engine
                                .open_verification(id, locale)
                                .await
                                .err()
                                .and_then(|error| browser_error(&error))
                        },
                        Message::BrowserResult,
                    );
                }
            }
            Message::BrowserResult(Some(key)) => self.banner = Some(key),
            Message::AnalyzeInBrowser(url, verify) => {
                if !self.preferences.browser_helper {
                    self.banner = Some("browser-disabled");
                    return Task::none();
                }
                let Some(engine) = self.engine.clone() else {
                    return Task::none();
                };
                if self.probe_tokens.contains_key(&url) {
                    return Task::none();
                }
                let Some(dialog) = &mut self.add else {
                    return Task::none();
                };
                dialog.previews.insert(url.clone(), add::Probe::Pending);
                let cancellation = CancellationToken::new();
                self.probe_tokens.insert(url.clone(), cancellation.clone());
                self.in_flight += 1;
                let locale = self.browser_locale();
                if engine.is_season_url(&url) {
                    return Task::perform(
                        async move {
                            let result = if verify {
                                engine.verify_link(&url, locale, &cancellation).await
                            } else {
                                Ok(())
                            };
                            let result = match result {
                                Ok(()) => engine.inspect_season(&url, &cancellation).await,
                                Err(error) => Err(error),
                            };
                            let preview = match result {
                                Ok(Some(season)) => add::Probe::Season(Box::new(season)),
                                Ok(None) => add::Probe::SeasonUnavailable,
                                Err(error) => add::season_inspection_error(error),
                            };
                            (url, preview)
                        },
                        |(url, preview)| Message::Probe(url, preview),
                    );
                }
                return Task::perform(
                    async move {
                        let result = if verify {
                            engine.verify_link(&url, locale, &cancellation).await
                        } else {
                            Ok(())
                        };
                        let result = match result {
                            Ok(()) => engine.inspect_link_in_browser(&url, &cancellation).await,
                            Err(error) => Err(error),
                        };
                        if let Ok(PageAnalysis::Direct(ref candidate)) = result
                            && candidate.group == CandidateGroup::Media
                            && ruscello_engine::is_manifest_url(&url)
                        {
                            let probe = add::inspect_media(engine, url.clone(), cancellation).await;
                            return (url, probe);
                        }
                        if result.as_ref().err().is_some_and(|error| {
                            matches!(
                                error,
                                ruscello_engine::EngineError::Resolver(
                                    ruscello_engine::ResolveError::Cancelled
                                )
                            )
                        }) {
                            return (url, add::Probe::Verification);
                        }
                        let probe = add::probe_result(result);
                        let probe =
                            add::refine_media_probe(engine, url.clone(), cancellation, probe).await;
                        (url, probe)
                    },
                    |(url, result)| Message::Probe(url, result),
                );
            }
            Message::AutoAcceptHosters(enabled) => {
                self.preferences.auto_accept_hosters = enabled;
                return self.save_preferences();
            }
            Message::MonitorClipboard(enabled) => {
                self.preferences.monitor_clipboard = enabled;
                self.clipboard_seen = None;
                return self.save_preferences();
            }
            Message::ClipboardTick if self.preferences.monitor_clipboard => {
                return clipboard::read().map(Message::ClipboardMonitor);
            }
            Message::ClipboardMonitor(Some(value))
                if self.preferences.monitor_clipboard && value.len() <= 65536 =>
            {
                let previous = self.clipboard_seen.replace(value.clone());
                if previous.as_ref().is_some_and(|seen| seen != &value)
                    && !self.settings
                    && self.remove.is_none()
                    && self.add.is_none()
                {
                    let entries = ruscello_engine::links(&value)
                        .into_iter()
                        .map(|url| url.to_string())
                        .collect::<Vec<_>>();
                    if !entries.is_empty() {
                        return self.update(Message::Incoming(entries));
                    }
                }
            }
            Message::HosterDomain(host) if !self.hoster_draft.busy => {
                self.hoster_draft.host = host;
                self.hoster_draft.password.0.clear();
                self.hoster_draft.username.clear();
                self.hoster_draft.result = None;
            }
            Message::HosterUsername(username) => self.hoster_draft.username = username,
            Message::HosterPassword(password) => self.hoster_draft.password = password,
            Message::SaveHoster | Message::RemoveHoster if !self.hoster_draft.busy => {
                let save = matches!(message, Message::SaveHoster);
                let host = self.hoster_draft.host.clone();
                let credentials = ruscello_engine::HosterCredentials {
                    username: self.hoster_draft.username.clone(),
                    password: std::mem::take(&mut self.hoster_draft.password.0),
                };
                self.hoster_draft.busy = true;
                return Task::perform(
                    async move {
                        if save {
                            ruscello_engine::KeyringAccounts::set(host, credentials)
                                .await
                                .map(|_| "hoster-saved")
                        } else {
                            ruscello_engine::KeyringAccounts::remove(host)
                                .await
                                .map(|()| "hoster-removed")
                        }
                        .unwrap_or("hoster-keyring-error")
                    },
                    Message::HosterSaved,
                );
            }
            Message::HosterSaved(result) => {
                self.hoster_draft.busy = false;
                self.hoster_draft.result = Some(result);
            }
            Message::TorrentInspected(key, result) => {
                self.inspect_tokens.remove(&key);
                if let Some(dialog) = &mut self.add {
                    dialog.apply_torrent_inspection(key, result);
                }
            }
            Message::ToggleTorrentFile(key, index) => {
                if let Some(dialog) = &mut self.add {
                    dialog.toggle_torrent_file(&key, index);
                }
            }
            Message::ToggleAllTorrentFiles(key, select_all) => {
                if let Some(dialog) = &mut self.add {
                    dialog.toggle_all_torrent_files(&key, select_all);
                }
            }
            Message::InspectMedia(url) => {
                let Some(engine) = self.engine.clone() else {
                    return Task::none();
                };
                if self.probe_tokens.contains_key(&url) {
                    return Task::none();
                }
                let Some(dialog) = &mut self.add else {
                    return Task::none();
                };
                dialog.previews.insert(url.clone(), add::Probe::Pending);
                let cancellation = CancellationToken::new();
                self.probe_tokens.insert(url.clone(), cancellation.clone());
                self.in_flight += 1;
                return Task::perform(
                    async move {
                        let preview = add::inspect_media(engine, url.clone(), cancellation).await;
                        (url, preview)
                    },
                    |(url, preview)| Message::Probe(url, preview),
                );
            }
            Message::SelectMediaFormat(url, format) => {
                if let Some(dialog) = &mut self.add {
                    dialog.set_media_format(&url, format);
                }
            }
            Message::TogglePlaylistItem(url, index) => {
                if let Some(dialog) = &mut self.add {
                    dialog.toggle_playlist_item(&url, index);
                }
            }
            Message::ToggleAllPlaylistItems(url, select_all) => {
                if let Some(dialog) = &mut self.add {
                    dialog.toggle_all_playlist_items(&url, select_all);
                }
            }
            Message::ToggleSeasonEpisode(url, id) => {
                if let Some(dialog) = &mut self.add {
                    dialog.toggle_season_episode(&url, &id);
                }
            }
            Message::ToggleAllSeasonEpisodes(url, select_all) => {
                if let Some(dialog) = &mut self.add {
                    dialog.toggle_all_season_episodes(&url, select_all);
                }
            }
            Message::SubmitAdd => {
                if let (Some(engine), Some(dialog)) = (self.engine.clone(), &mut self.add) {
                    if !dialog.can_submit() {
                        return Task::none();
                    }
                    let requests = dialog.requests(self.strings.get("imported-links"));
                    if !requests.is_empty() && !dialog.submitting {
                        dialog.submitting = true;
                        return Task::perform(
                            async move {
                                let result = engine.add_groups(requests).await;
                                result
                                    .inspect_err(|_| {
                                        tracing::debug!("Could not queue imported downloads")
                                    })
                                    .is_ok()
                            },
                            Message::Added,
                        );
                    }
                }
            }
            Message::Added(success) => {
                if let Some(dialog) = &mut self.add {
                    dialog.submitting = false;
                }
                let inputs = std::mem::take(&mut self.deferred_inputs);
                if success {
                    let close = self.interaction(Message::CloseAdd);
                    if inputs.is_empty() {
                        return close;
                    }
                    let open = self.update(Message::Incoming(inputs));
                    return Task::batch([close, open]);
                }
                self.banner = Some("add-failed");
                if !inputs.is_empty() {
                    return self.update(Message::Incoming(inputs));
                }
            }
            Message::Modifiers(modifiers) => self.modifiers = modifiers,
            Message::Shortcut(shortcut) => return self.shortcut(shortcut),
            Message::Menu(id) => {
                if !self.queue.downloads.contains_key(&id) {
                    return Task::none();
                }
                self.row_drag = None;
                self.text_menu = None;
                if !self.selection.contains(&id) {
                    self.selection.clear();
                    self.selection.insert(id);
                }
                self.queue.selected = Some(id);
                if !self.detail_tab.allowed(self.selected_is_torrent()) {
                    self.detail_tab = DetailTab::General;
                }
                self.menu = Some(self.cursor);
                return self.sync_details_after_selection();
            }
            Message::CloseMenu => self.menu = None,
            Message::RowAction(action) => return self.row_action(action),
            Message::Hover(id) => {
                self.hovered = id;
                if self.row_drag.is_some() && id.is_some() {
                    self.update_row_drag();
                }
            }
            Message::SingleAction(id, action) => {
                self.selection.clear();
                self.selection.insert(id);
                self.queue.selected = Some(id);
                return self.row_action(action);
            }
            Message::DeleteFiles(delete) => {
                if let Some((_, choice)) = &mut self.remove {
                    *choice = delete;
                }
            }
            Message::ConfirmRemove => {
                if let Some((ids, delete)) = self.remove.take() {
                    return self.command(
                        ids.into_iter()
                            .map(|id| Command::Remove(id, delete))
                            .collect(),
                    );
                }
            }
            Message::CancelRemove => self.remove = None,
            Message::PauseAll => {
                let downloads = self.queue.downloads.values();
                let pause = self.can_pause_all();
                return self.command(
                    downloads
                        .filter_map(|download| {
                            if pause && actions::can_pause(download.status()) {
                                Some(Command::Pause(download.id))
                            } else if !pause
                                && matches!(download.status(), Status::Paused | Status::Stopped)
                            {
                                Some(Command::Resume(download.id))
                            } else {
                                None
                            }
                        })
                        .collect(),
                );
            }
            Message::AlternateSpeed => {
                if !self.alternate_pending
                    && let Some(engine) = self.engine.clone()
                {
                    self.alternate_pending = true;
                    let enabled = !self.alternate_speed;
                    let rate = enabled.then_some(self.preferences.alternate_bandwidth);
                    return Task::perform(
                        async move { engine.set_temporary_bandwidth(rate).await.is_ok() },
                        move |success| Message::AlternateApplied(enabled, success),
                    );
                }
            }
            Message::AlternateApplied(enabled, success) => {
                self.alternate_pending = false;
                if success {
                    self.alternate_speed = enabled;
                } else {
                    self.banner = Some("action-failed");
                }
            }
            Message::ActionResult(false) => self.banner = Some("action-failed"),
            other => return self.update_settings(other),
        }
        Task::none()
    }

    fn update_settings(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::SettingsPage(page) => {
                self.page = page;
                let already_open = self.settings;
                #[cfg(windows)]
                if already_open && page == Page::General {
                    return self.read_nvidia_profile();
                }
                let open = if already_open {
                    Task::none()
                } else {
                    self.update(Message::Settings(true))
                };
                if page == Page::Integrations {
                    return Task::batch([
                        open,
                        Task::perform(settings::lan_address(), Message::LanAddress),
                    ]);
                }
                return open;
            }
            Message::Renderer(renderer) => {
                self.preferences.renderer = renderer;
                return self.save_preferences();
            }
            #[cfg(windows)]
            Message::NvidiaProfile(action) => {
                use crate::nvidia::{Action, State};
                let allowed = match action {
                    Action::Read => true,
                    Action::Enable => {
                        self.nvidia_profile == State::Available
                            && self.preferences.renderer == Renderer::Hardware
                    }
                    Action::Restore => self.nvidia_profile == State::Managed,
                };
                if allowed && !self.nvidia_busy && !self.closing {
                    self.nvidia_busy = true;
                    self.nvidia_profile = State::Checking;
                    return Task::perform(
                        crate::nvidia::run(self.config.clone(), action),
                        Message::NvidiaProfileResult,
                    );
                }
            }
            #[cfg(windows)]
            Message::NvidiaProfileResult(outcome) => {
                self.nvidia_busy = false;
                self.nvidia_profile = outcome.state;
                self.nvidia_restart |= outcome.changed;
                if self.closing {
                    return self.finish_close();
                }
            }
            Message::SettingNumber(field, value) => {
                self.settings_draft.fields[field.index()] = value
            }
            Message::ConnectionPreset(preset) => {
                self.settings_draft.apply_connection_preset(preset)
            }
            Message::FuckingFastBatch(enabled) => self.settings_draft.fuckingfast_batch = enabled,
            Message::SaveLimits => {
                let Some((limits, alternate, port)) = self.settings_draft.parse(self.queue.limits)
                else {
                    self.banner = Some("invalid-settings");
                    return Task::none();
                };
                self.preferences.alternate_bandwidth = alternate;
                self.preferences.lan_port = port;
                let enabled = self.alternate_speed;
                let change = self.engine.clone().map_or_else(Task::none, |engine| {
                    Task::perform(
                        async move {
                            engine.set_limits(limits).await.is_ok()
                                && (!enabled
                                    || engine
                                        .set_temporary_bandwidth(Some(alternate))
                                        .await
                                        .is_ok())
                        },
                        Message::ActionResult,
                    )
                });
                return Task::batch([change, self.save_preferences(), self.sync_api()]);
            }
            Message::ChooseFolder(folder) => {
                return Task::perform(settings::pick_folder(), move |path| {
                    Message::SettingsFolder(folder, path)
                });
            }
            Message::SettingsFolder(folder, Some(path)) => {
                match folder {
                    Folder::Default => self.preferences.default_folder = Some(path),
                    Folder::Temporary => self.preferences.temporary_folder = Some(path),
                    Folder::Category(id) => {
                        let mut categories = self.queue.categories.clone();
                        if let Some(policy) = categories
                            .categories
                            .iter_mut()
                            .find(|policy| policy.category.id == id)
                        {
                            policy.category.destination = Some(path);
                            return self.save_categories(categories);
                        }
                        return Task::none();
                    }
                }
                return self.save_preferences();
            }
            Message::ClearTemporary => {
                self.preferences.temporary_folder = None;
                return self.save_preferences();
            }
            Message::LanEnabled(value) => {
                self.preferences.lan_enabled = value;
                return Task::batch([
                    self.save_preferences(),
                    self.sync_api(),
                    if value {
                        Task::perform(settings::lan_address(), Message::LanAddress)
                    } else {
                        Task::none()
                    },
                ]);
            }
            Message::LanAuth(value) => {
                self.preferences.lan_auth = value;
                return Task::batch([self.save_preferences(), self.sync_api()]);
            }
            Message::LanAddress(address) => self.lan_address = address,
            Message::LanStatusUpdated(Some(status)) => self.lan_status = status,
            Message::LanStatusUpdated(None) => {}
            Message::LanPassword(password) => self.lan_password = password,
            Message::SaveLanPassword => {
                if self.lan_password.0.is_empty() {
                    return Task::none();
                }
                let password = settings::LanPassword(std::mem::take(&mut self.lan_password.0));
                let data_dir = self.data_dir.clone();
                return Task::perform(
                    settings::save_lan_password(data_dir, password),
                    Message::LanPasswordSaved,
                );
            }
            Message::LanPasswordSaved(outcome) => {
                if let Some(hash) = outcome.hash {
                    self.lan_password_hash = Some(hash);
                }
                self.banner = Some(if outcome.keyring_saved {
                    "lan-password-saved"
                } else {
                    "lan-password-failed"
                });
                return self.sync_api();
            }
            Message::CopyLanUrl => {
                if let Some(url) = self.lan_url() {
                    self.banner = Some("lan-url-copied");
                    return clipboard::write(url);
                }
            }
            Message::OpenLanUrl => {
                if let Some(url) = self.lan_url() {
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || open::that_detached(url).is_ok())
                                .await
                                .unwrap_or(false)
                        },
                        Message::ActionResult,
                    );
                }
            }
            Message::StartPairing => {
                if let Some(control) = self.api_control.as_ref() {
                    match control.start_pairing_window() {
                        Ok(overview) => self.pairing = overview,
                        Err(_) => self.banner = Some("action-failed"),
                    }
                }
            }
            Message::CancelPairing => {
                if let Some(control) = self.api_control.as_ref() {
                    control.cancel_pairing_window();
                    self.pairing = control.pairing_status();
                }
            }
            Message::ApprovePairing(request_id) => {
                if let Some(control) = self.api_control.as_ref() {
                    match control.approve_pairing(&request_id) {
                        Ok(overview) => {
                            self.pairing = overview;
                            self.banner = Some("extension-pair-approved");
                        }
                        Err(_) => self.banner = Some("action-failed"),
                    }
                }
            }
            Message::RejectPairing(request_id) => {
                if let Some(control) = self.api_control.as_ref() {
                    match control.reject_pairing(&request_id) {
                        Ok(overview) => self.pairing = overview,
                        Err(_) => self.banner = Some("action-failed"),
                    }
                }
            }
            Message::RevokePairing => {
                if let Some(control) = self.api_control.as_ref() {
                    match control.revoke_extension_tokens() {
                        Ok(_) => {
                            self.pairing = control.pairing_status();
                            self.banner = Some("extension-pair-revoked");
                        }
                        Err(_) => self.banner = Some("action-failed"),
                    }
                }
            }
            Message::PairingTick => {
                if let Some(control) = self.api_control.as_ref() {
                    self.pairing = control.pairing_status();
                }
            }
            Message::CheckAutomatically(value) => {
                self.preferences.check_updates = value;
                return self.save_preferences();
            }
            Message::CheckUpdates
                if !self.closing
                    && self.update_progress.is_none()
                    && !matches!(self.update_status, UpdateStatus::Checking) =>
            {
                self.update_status = UpdateStatus::Checking;
                return Task::perform(updater::check_updates(), Message::UpdateChecked);
            }
            Message::UpdateChecked(status) => self.update_status = status,
            Message::InstallUpdate if self.can_install_update() => {
                if let UpdateStatus::Available(release) = &self.update_status
                    && let Some(asset) = release.asset.clone()
                {
                    self.banner = None;
                    self.update_progress = Some(UpdateProgress::default());
                    return Task::stream(iced::stream::channel(
                        16,
                        |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
                            use iced::futures::SinkExt as _;
                            let prepared = updater::download_and_install(asset, |progress| {
                                let _ = output.clone().try_send(Message::UpdateProgress(progress));
                            })
                            .await
                            .inspect_err(
                                |error| tracing::debug!(%error, "Could not stage the update"),
                            )
                            .ok();
                            let _ = output.send(Message::UpdateStaged(prepared)).await;
                        },
                    ));
                }
            }
            Message::UpdateProgress(progress) => self.update_progress = Some(progress),
            Message::UpdateStaged(prepared) => {
                self.update_progress = None;
                if self.closing {
                    return Task::none();
                }
                if let Some(prepared) = prepared {
                    self.staged_update = Some(prepared);
                    self.stopping_for_update = true;
                    return self.quit();
                }
                self.banner = Some("update-download-error");
            }
            Message::OpenRelease => {
                if let UpdateStatus::Available(release) = &self.update_status {
                    let url = release.html_url.clone();
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || open::that_detached(url).is_ok())
                                .await
                                .unwrap_or(false)
                        },
                        Message::ActionResult,
                    );
                }
            }
            Message::CopyDiagnostics => {
                return clipboard::write(settings::diagnostics(self.renderer));
            }
            Message::OpenLogs => {
                return Task::perform(settings::open_latest_log(), Message::ActionResult);
            }
            Message::TorrentOption(option, value) => {
                match option {
                    settings::TorrentOption::Dht => self.preferences.torrent.dht = value,
                    settings::TorrentOption::Utp => self.preferences.torrent.utp = value,
                    settings::TorrentOption::Pex => self.preferences.torrent.pex = value,
                    settings::TorrentOption::Upnp => self.preferences.torrent.upnp = value,
                    settings::TorrentOption::Lsd => self.preferences.torrent.lsd = value,
                }
                return self.save_preferences();
            }
            Message::TorrentField(field, value) => {
                match field {
                    settings::TorrentField::Port => self.preferences.torrent.port = value,
                    settings::TorrentField::DownloadLimit => {
                        self.preferences.torrent.download_limit = value
                    }
                    settings::TorrentField::UploadLimit => {
                        self.preferences.torrent.upload_limit = value
                    }
                    settings::TorrentField::Ratio => self.preferences.torrent.seed_ratio = value,
                    settings::TorrentField::Minutes => {
                        self.preferences.torrent.seed_minutes = value
                    }
                    settings::TorrentField::MaxPeers => self.preferences.torrent.max_peers = value,
                    settings::TorrentField::MaxGlobalPeers => {
                        self.preferences.torrent.max_global_peers = value
                    }
                    settings::TorrentField::Interface => self.preferences.torrent.interface = value,
                    settings::TorrentField::Blocklist => self.preferences.torrent.blocklist = value,
                }
                return self.save_preferences();
            }
            Message::PickBlocklist => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .pick_file()
                            .await
                            .map(|file| file.path().to_path_buf())
                    },
                    Message::BlocklistPicked,
                );
            }
            Message::BlocklistPicked(Some(path)) => {
                self.preferences.torrent.blocklist = path.display().to_string();
                return self.save_preferences();
            }
            Message::SaveTorrentSettings => {
                let Some(settings) = self.preferences.torrent.to_settings() else {
                    self.banner = Some("invalid-settings");
                    return Task::none();
                };
                let change = self.engine.clone().map_or_else(Task::none, |engine| {
                    Task::perform(
                        async move {
                            use ruscello_engine::{EngineError, TorrentError};
                            engine.set_torrent_settings(settings).await.map_err(
                                |error| match error {
                                    EngineError::Torrent(TorrentError::PortUnavailable(_)) => {
                                        "torrent-port-unavailable"
                                    }
                                    EngineError::Torrent(TorrentError::InvalidInterface(_)) => {
                                        "torrent-interface-unavailable"
                                    }
                                    EngineError::Torrent(
                                        TorrentError::InterfaceBindingUnsupported,
                                    ) => "torrent-interface-unsupported",
                                    _ => "action-failed",
                                },
                            )?;
                            engine
                                .torrent_telemetry()
                                .await
                                .map_err(|_| "action-failed")
                        },
                        Message::TorrentSettingsApplied,
                    )
                });
                return Task::batch([change, self.save_preferences()]);
            }
            Message::TorrentSettingsApplied(Ok(telemetry)) => {
                self.queue.torrent_telemetry(telemetry);
            }
            Message::TorrentSettingsApplied(Err(message)) => self.banner = Some(message),
            Message::TorrentDetails(id, details) => {
                self.details_in_flight = false;
                if self.queue.selected == Some(id) {
                    self.torrent_details = details.map(|snapshot| (id, snapshot));
                }
            }
            Message::SetTorrentFilePriority(id, file_index, include) => {
                let Some((details_id, snapshot)) = &self.torrent_details else {
                    return Task::none();
                };
                if *details_id != id {
                    return Task::none();
                }
                let only_files: Vec<usize> = snapshot
                    .files
                    .iter()
                    .filter_map(|file| {
                        let keep = if file.index == file_index {
                            include
                        } else {
                            file.priority == TorrentFilePriority::Download
                        };
                        keep.then_some(file.index)
                    })
                    .collect();
                if let Some(engine) = self.engine.clone() {
                    self.details_in_flight = true;
                    return Task::perform(
                        async move {
                            let ok = engine.set_torrent_files(id, only_files).await.is_ok();
                            let details = engine.torrent_details(id).await.ok().flatten();
                            (id, ok, details)
                        },
                        |(id, ok, details)| Message::TorrentFilePriorityUpdated(id, ok, details),
                    );
                }
            }
            Message::TorrentFilePriorityUpdated(id, ok, details) => {
                self.details_in_flight = false;
                if !ok {
                    self.banner = Some("action-failed");
                }
                if self.queue.selected == Some(id)
                    && let Some(snapshot) = details
                {
                    self.torrent_details = Some((id, snapshot));
                }
            }
            Message::CategoryEdit(field, value) => match field {
                settings::CategoryEdit::Name => self.category_draft.name = value,
                settings::CategoryEdit::Rule => self.category_draft.rule = value,
            },
            Message::CategoryTarget(id) => self.category_draft.category = Some(id),
            Message::CreateCategory => {
                let name = self.category_draft.name.trim();
                if name.is_empty() {
                    return Task::none();
                }
                let mut categories = self.queue.categories.clone();
                let ids = categories
                    .categories
                    .iter()
                    .map(|policy| policy.category.id)
                    .collect::<BTreeSet<_>>();
                let id = (1..).map(CategoryId).find(|id| !ids.contains(id));
                let Some(id) = id else {
                    return Task::none();
                };
                categories.categories.push(ruscello_engine::CategoryPolicy {
                    category: ruscello_core::Category {
                        id,
                        name: name.to_owned(),
                        destination: None,
                    },
                    limits: ruscello_engine::CategoryLimits::default(),
                });
                self.category_draft.name.clear();
                return self.save_categories(categories);
            }
            Message::AddCategoryRule => {
                let mut categories = self.queue.categories.clone();
                let Some(category) = self.category_draft.category else {
                    return Task::none();
                };
                let rule = self.category_draft.rule.trim();
                if rule.is_empty() {
                    return Task::none();
                }
                let matcher = match rule.split_once(':') {
                    Some(("domain", value)) => {
                        ruscello_engine::CategoryMatch::Domain(value.to_owned())
                    }
                    Some(("regex", value)) => {
                        ruscello_engine::CategoryMatch::Regex(value.to_owned())
                    }
                    Some(("extension", value)) => {
                        ruscello_engine::CategoryMatch::Extension(value.to_owned())
                    }
                    _ => ruscello_engine::CategoryMatch::Extension(rule.to_owned()),
                };
                categories
                    .rules
                    .push(ruscello_engine::CategoryRule { matcher, category });
                self.category_draft.rule.clear();
                return self.save_categories(categories);
            }
            Message::RemoveCategoryRule(index) => {
                let mut categories = self.queue.categories.clone();
                if index < categories.rules.len() {
                    categories.rules.remove(index);
                    return self.save_categories(categories);
                }
            }
            Message::SidecarConsent(kind, enabled) => {
                match kind {
                    SidecarKind::YtDlp => self.preferences.sidecars.ytdlp_consent = enabled,
                    SidecarKind::Ffmpeg => self.preferences.sidecars.ffmpeg_consent = enabled,
                }
                self.sidecar_draft.message = None;
                return self.apply_sidecar_settings();
            }
            Message::SidecarAutoUpdate(enabled) => {
                self.preferences.sidecars.ytdlp_auto_update = enabled;
                self.sidecar_draft.message = None;
                return self.apply_sidecar_settings();
            }
            Message::SidecarCustomPath(kind, value) => {
                self.sidecar_draft.set_path(kind, value);
                self.sidecar_draft.message = None;
            }
            Message::PickSidecarPath(kind) => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .pick_file()
                            .await
                            .map(|file| file.path().to_path_buf())
                    },
                    move |path| Message::SidecarPathPicked(kind, path),
                );
            }
            Message::SidecarPathPicked(kind, Some(path)) => {
                self.sidecar_draft
                    .set_path(kind, path.display().to_string());
                self.sidecar_draft.message = Some("sidecar-paths-saved");
                return self.commit_sidecar_paths();
            }
            Message::SaveSidecarSettings => {
                self.sidecar_draft.message = Some("sidecar-paths-saved");
                return self.commit_sidecar_paths();
            }
            Message::SidecarStatusLoaded(status) => {
                if status.is_some() {
                    self.sidecar_draft.status = status;
                }
            }
            Message::InstallSidecar(kind) => {
                let consented = match kind {
                    SidecarKind::YtDlp => self.preferences.sidecars.ytdlp_consent,
                    SidecarKind::Ffmpeg => self.preferences.sidecars.ffmpeg_consent,
                };
                if !consented {
                    self.sidecar_draft.message = Some("sidecar-consent-error");
                    return Task::none();
                }
                if self.sidecar_draft.busy.is_some() {
                    return Task::none();
                }
                let Some(engine) = self.engine.clone() else {
                    return Task::none();
                };
                self.preferences.sidecars.ytdlp_custom_path =
                    settings::SidecarDraft::parse_custom_path(
                        &self.sidecar_draft.ytdlp_custom_path,
                    );
                self.preferences.sidecars.ffmpeg_custom_path =
                    settings::SidecarDraft::parse_custom_path(
                        &self.sidecar_draft.ffmpeg_custom_path,
                    );
                let sidecars = self.preferences.sidecars.clone();
                self.sidecar_draft.busy = Some(kind);
                self.sidecar_draft.message = None;
                return Task::perform(
                    async move {
                        if let Err(error) = engine.set_sidecar_settings(sidecars).await {
                            tracing::debug!(%error, "Could not update sidecar settings");
                            return Err("sidecar-install-failed");
                        }
                        if let Err(error) = engine
                            .install_sidecar(kind, &CancellationToken::new())
                            .await
                        {
                            tracing::debug!(%error, ?kind, "Sidecar installation failed");
                            return Err(match error {
                                ruscello_engine::EngineError::Media(
                                    MediaError::ConsentRequired(_),
                                ) => "sidecar-consent-error",
                                _ => "sidecar-install-failed",
                            });
                        }
                        engine
                            .sidecar_status()
                            .await
                            .map_err(|_| "sidecar-install-failed")
                    },
                    move |result| Message::SidecarInstallResult(kind, result),
                );
            }
            Message::SidecarInstallResult(_kind, result) => {
                self.sidecar_draft.busy = None;
                match result {
                    Ok(status) => {
                        self.sidecar_draft.status = Some(status);
                        self.sidecar_draft.message = None;
                    }
                    Err(key) => {
                        self.sidecar_draft.message = Some(key);
                    }
                }
            }
            Message::SidecarAutoUpdated(Some(status)) => {
                self.sidecar_draft.status = Some(status);
            }
            Message::CancelCompletionCountdown => {
                self.queue.completion_countdown = None;
                if let Some(engine) = &self.engine {
                    let engine = engine.clone();
                    return Task::perform(
                        async move { engine.cancel_completion_action().await.is_ok() },
                        Message::ActionResult,
                    );
                }
            }
            Message::Automation(msg) => return self.handle_automation(msg),
            _ => {}
        }
        Task::none()
    }

    fn commit_sidecar_paths(&mut self) -> Task<Message> {
        self.preferences.sidecars.ytdlp_custom_path =
            settings::SidecarDraft::parse_custom_path(&self.sidecar_draft.ytdlp_custom_path);
        self.preferences.sidecars.ffmpeg_custom_path =
            settings::SidecarDraft::parse_custom_path(&self.sidecar_draft.ffmpeg_custom_path);
        self.apply_sidecar_settings()
    }

    fn apply_sidecar_settings(&mut self) -> Task<Message> {
        let settings = self.preferences.sidecars.clone();
        let sync = self.engine.clone().map_or_else(Task::none, |engine| {
            Task::perform(
                async move {
                    if let Err(error) = engine.set_sidecar_settings(settings).await {
                        tracing::debug!(%error, "Could not persist sidecar settings");
                        return None;
                    }
                    engine.sidecar_status().await.ok()
                },
                Message::SidecarStatusLoaded,
            )
        });
        Task::batch([sync, self.save_preferences()])
    }

    fn refresh_sidecar_status(&self) -> Task<Message> {
        self.engine.clone().map_or_else(Task::none, |engine| {
            Task::perform(
                async move { engine.sidecar_status().await.ok() },
                Message::SidecarStatusLoaded,
            )
        })
    }

    fn handle_automation(&mut self, msg: AutomationMsg) -> Task<Message> {
        let draft = &mut self.automation_draft;
        match msg {
            AutomationMsg::TogglePreventSleep(enabled) => draft.prevent_sleep_when_active = enabled,
            AutomationMsg::CompletionActionChanged(action) => draft.completion_action = action,
            AutomationMsg::CompletionCountdownChanged(value) => {
                draft.completion_countdown_secs = value
            }
            AutomationMsg::ToggleScheduleEnabled(enabled) => draft.schedule_enabled = enabled,
            AutomationMsg::OutsideHoursModeChanged(mode) => draft.outside_mode = mode,
            AutomationMsg::OutsideHoursSpeedChanged(value) => draft.outside_speed_bps = value,
            AutomationMsg::AddScheduleRule => draft.add_schedule_rule(),
            AutomationMsg::RemoveScheduleRule(index) => {
                if index < draft.schedule_rules.len() {
                    draft.schedule_rules.remove(index);
                }
            }
            AutomationMsg::ToggleScheduleRuleEnabled(index, enabled) => {
                if let Some(rule) = draft.schedule_rules.get_mut(index) {
                    rule.enabled = enabled;
                }
            }
            AutomationMsg::ScheduleRuleName(index, value) => {
                if let Some(rule) = draft.schedule_rules.get_mut(index) {
                    rule.name = value;
                }
            }
            AutomationMsg::ScheduleRuleStart(index, value) => {
                if let Some(rule) = draft.schedule_rules.get_mut(index) {
                    rule.start_hhmm = value;
                }
            }
            AutomationMsg::ScheduleRuleEnd(index, value) => {
                if let Some(rule) = draft.schedule_rules.get_mut(index) {
                    rule.end_hhmm = value;
                }
            }
            AutomationMsg::ScheduleRuleDay(index, day_bit, enabled) => {
                if let Some(rule) = draft.schedule_rules.get_mut(index) {
                    let mask = 1_u8 << (day_bit.min(6));
                    let next = if enabled {
                        rule.days.bits() | mask
                    } else {
                        rule.days.bits() & !mask
                    };
                    rule.days = WeekdayMask::from_bits(next);
                }
            }
            AutomationMsg::ScheduleRuleModeChanged(index, mode) => {
                if let Some(rule) = draft.schedule_rules.get_mut(index) {
                    rule.mode = mode;
                }
            }
            AutomationMsg::ScheduleRuleSpeedChanged(index, value) => {
                if let Some(rule) = draft.schedule_rules.get_mut(index) {
                    rule.speed_bps = value;
                }
            }
            AutomationMsg::ToggleAutoVerifyChecksums(enabled) => {
                draft.auto_verify_checksums = enabled
            }
            AutomationMsg::ToggleAutoExtract(enabled) => draft.auto_extract = enabled,
            AutomationMsg::ToggleExtractSubfolder(enabled) => {
                draft.extract_into_subfolder = enabled
            }
            AutomationMsg::ToggleDeleteArchives(enabled) => {
                draft.delete_archives_after_extraction = enabled
            }
            AutomationMsg::ArchivePasswordInput(value) => draft.new_archive_password = value,
            AutomationMsg::AddArchivePassword => {
                let candidate = draft.new_archive_password.trim();
                if !candidate.is_empty() && !draft.archive_passwords.iter().any(|p| p == candidate)
                {
                    draft.archive_passwords.push(candidate.to_owned());
                }
                draft.new_archive_password.clear();
            }
            AutomationMsg::RemoveArchivePassword(index) => {
                if index < draft.archive_passwords.len() {
                    draft.archive_passwords.remove(index);
                }
            }
            AutomationMsg::ExternalExtractorChanged(value) => draft.external_extractor_path = value,
            AutomationMsg::PickExternalExtractor => {
                return Task::perform(settings::pick_file(), |path| {
                    Message::Automation(AutomationMsg::PickedExternalExtractor(path))
                });
            }
            AutomationMsg::PickedExternalExtractor(Some(path)) => {
                draft.external_extractor_path = path.to_string_lossy().into_owned();
            }
            AutomationMsg::PickedExternalExtractor(None) => {}
            AutomationMsg::PostCommandChanged(value) => draft.post_download_command = value,
            AutomationMsg::PostTimeoutChanged(value) => draft.post_download_timeout_secs = value,
            AutomationMsg::ToggleWatchEnabled(enabled) => draft.watch_enabled = enabled,
            AutomationMsg::WatchPollChanged(value) => draft.watch_poll_interval_secs = value,
            AutomationMsg::AddWatchRule => {
                draft.add_watch_rule(self.default_destination.clone());
            }
            AutomationMsg::PickNewWatchRuleDir => {
                return Task::perform(settings::pick_folder(), |path| {
                    Message::Automation(AutomationMsg::PickedNewWatchRuleDir(path))
                });
            }
            AutomationMsg::PickedNewWatchRuleDir(Some(path)) => {
                draft.add_watch_rule(path);
            }
            AutomationMsg::PickedNewWatchRuleDir(None) => {}
            AutomationMsg::RemoveWatchRule(index) => {
                if index < draft.watch_rules.len() {
                    draft.watch_rules.remove(index);
                }
            }
            AutomationMsg::ToggleWatchRuleEnabled(index, enabled) => {
                if let Some(rule) = draft.watch_rules.get_mut(index) {
                    rule.enabled = enabled;
                }
            }
            AutomationMsg::WatchRuleDirChanged(index, value) => {
                if let Some(rule) = draft.watch_rules.get_mut(index) {
                    rule.directory = value;
                }
            }
            AutomationMsg::PickWatchRuleDir(index) => {
                return Task::perform(settings::pick_folder(), move |path| {
                    Message::Automation(AutomationMsg::PickedWatchRuleDir(index, path))
                });
            }
            AutomationMsg::PickedWatchRuleDir(index, Some(path)) => {
                if let Some(rule) = draft.watch_rules.get_mut(index) {
                    rule.directory = path.to_string_lossy().into_owned();
                }
            }
            AutomationMsg::PickedWatchRuleDir(_, None) => {}
            AutomationMsg::ToggleWatchRuleTorrents(index, enabled) => {
                if let Some(rule) = draft.watch_rules.get_mut(index) {
                    rule.import_torrents = enabled;
                }
            }
            AutomationMsg::ToggleWatchRuleDlc(index, enabled) => {
                if let Some(rule) = draft.watch_rules.get_mut(index) {
                    rule.import_dlc = enabled;
                }
            }
            AutomationMsg::ToggleWatchRuleTxt(index, enabled) => {
                if let Some(rule) = draft.watch_rules.get_mut(index) {
                    rule.import_txt = enabled;
                }
            }
            AutomationMsg::WatchRuleCategoryChanged(index, value) => {
                if let Some(rule) = draft.watch_rules.get_mut(index) {
                    rule.category = value;
                }
            }
            AutomationMsg::WatchRuleBehaviorChanged(index, behavior) => {
                if let Some(rule) = draft.watch_rules.get_mut(index) {
                    rule.processed_behavior = behavior;
                }
            }
            AutomationMsg::Save => {
                let Some(settings) = draft.to_settings() else {
                    self.banner = Some("invalid-settings");
                    return Task::none();
                };
                self.queue.automation = settings.clone();
                if let Some(engine) = &self.engine {
                    let engine = engine.clone();
                    return Task::perform(
                        async move { engine.set_automation_settings(settings).await.is_ok() },
                        |ok| Message::Automation(AutomationMsg::Saved(ok)),
                    );
                }
            }
            AutomationMsg::Saved(ok) => {
                if !ok {
                    self.banner = Some("action-failed");
                }
            }
            AutomationMsg::ScanWatchNow => {
                if let Some(engine) = &self.engine {
                    let engine = engine.clone();
                    return Task::perform(
                        async move { engine.scan_watch_folders_now().await.is_ok() },
                        |ok| Message::Automation(AutomationMsg::WatchScanned(ok)),
                    );
                }
            }
            AutomationMsg::WatchScanned(ok) => {
                self.banner = Some(if ok {
                    "watch-scan-complete"
                } else {
                    "action-failed"
                });
            }
        }
        Task::none()
    }

    fn maybe_auto_update_ytdlp(&self) -> Task<Message> {
        if !self.preferences.sidecars.ytdlp_consent || !self.preferences.sidecars.ytdlp_auto_update
        {
            return Task::none();
        }
        self.engine.clone().map_or_else(Task::none, |engine| {
            Task::perform(
                async move {
                    let updated = engine
                        .maybe_auto_update_ytdlp(&CancellationToken::new())
                        .await
                        .ok()
                        .flatten();
                    if updated.is_some() {
                        engine.sidecar_status().await.ok()
                    } else {
                        None
                    }
                },
                Message::SidecarAutoUpdated,
            )
        })
    }

    fn save_categories(&self, categories: ruscello_engine::CategorySettings) -> Task<Message> {
        self.engine.clone().map_or_else(Task::none, |engine| {
            Task::perform(
                async move { engine.set_categories(categories).await.is_ok() },
                Message::ActionResult,
            )
        })
    }

    pub(crate) fn system_download_folder(&self) -> &std::path::Path {
        &self.default_destination
    }

    pub(crate) fn lan_url(&self) -> Option<String> {
        if let LanStatus::Active { display_url, .. } = &self.lan_status {
            return Some(display_url.clone());
        }
        self.lan_address
            .map(|ip| format!("http://{ip}:{}", self.preferences.lan_port))
    }

    fn start_api(&self) -> Task<Message> {
        let Some(engine) = self.engine.clone() else {
            return Task::none();
        };
        let data_dir = self.data_dir.clone();
        let config_lan_enabled = self.preferences.lan_enabled;
        let lan_port = self.preferences.lan_port.get();
        let lan_auth_required = self.preferences.lan_auth;
        let alternate_bandwidth = self.preferences.alternate_bandwidth;
        let locale = self.preferences.locale.language();
        let theme = api_theme(self.preferences.appearance);
        let allow_dlc_fallback = self.preferences.dlc_fallback;
        Task::perform(
            async move {
                let password_hash = settings::load_lan_password_hash(data_dir.clone()).await;
                let config = ApiConfig {
                    data_dir,
                    local_port: DEFAULT_LOCAL_PORT,
                    fallback_to_ephemeral_local_port: true,
                    cli_token: None,
                    extension_token_hashes: Vec::new(),
                    lan_enabled: config_lan_enabled,
                    lan_port,
                    lan_auth_required,
                    lan_password_hash: password_hash.clone(),
                    alternate_bandwidth,
                    locale,
                    theme,
                    allow_dlc_fallback,
                };
                match ApiServer::start(engine, config).await {
                    Ok(handle) => {
                        let controller = handle.controller();
                        let lan_status = handle.lan_status();
                        let pairing = handle.pairing_status();
                        Some(Box::new(ApiStartup {
                            handle: Arc::new(tokio::sync::Mutex::new(Some(handle))),
                            controller,
                            lan_status,
                            pairing,
                            password_hash,
                        }))
                    }
                    Err(error) => {
                        tracing::debug!(%error, "Could not start the local API server");
                        None
                    }
                }
            },
            Message::ApiStarted,
        )
    }

    fn sync_api(&self) -> Task<Message> {
        let Some(api) = self.api.clone() else {
            return Task::none();
        };
        let update = ApiRuntimeUpdate {
            lan_enabled: self.preferences.lan_enabled,
            lan_port: self.preferences.lan_port.get(),
            lan_auth_required: self.preferences.lan_auth,
            lan_password_hash: self.lan_password_hash.clone(),
            alternate_bandwidth: self.preferences.alternate_bandwidth,
            locale: self.preferences.locale.language(),
            theme: api_theme(self.preferences.appearance),
        };
        Task::perform(
            async move {
                let mut guard = api.lock().await;
                if let Some(handle) = guard.as_mut() {
                    Some(handle.apply_update(update).await)
                } else {
                    None
                }
            },
            Message::LanStatusUpdated,
        )
    }

    fn refresh_add(&mut self) -> Task<Message> {
        let Some(dialog) = &mut self.add else {
            return Task::none();
        };
        let (urls, torrents) = dialog.refresh();
        let active_torrents: HashSet<String> = dialog.torrent_previews.keys().cloned().collect();
        self.inspect_tokens.retain(|key, token| {
            let keep = active_torrents.contains(key);
            if !keep {
                token.cancel();
            }
            keep
        });
        let paths = dialog.new_containers();
        for (url, token) in &self.probe_tokens {
            if !dialog.previews.contains_key(url) {
                token.cancel();
            }
        }
        self.pending_probes
            .retain(|url| dialog.previews.contains_key(url));
        self.pending_probes.extend(urls);
        let fallback = self.preferences.dlc_fallback;
        let import = Task::batch(paths.into_iter().map(|path| {
            Task::perform(
                add::import(self.engine.clone(), path, fallback),
                |(path, result)| Message::Imported(path, result),
            )
        }));
        Task::batch([
            self.run_probes(),
            self.run_torrent_inspections(torrents),
            import,
        ])
    }

    fn run_torrent_inspections(&mut self, keys: Vec<String>) -> Task<Message> {
        let mut tasks = Vec::new();
        for key in keys {
            if self.inspect_tokens.contains_key(&key) {
                continue;
            }
            let source = add::torrent_source(&key);
            let token = CancellationToken::new();
            self.inspect_tokens.insert(key.clone(), token.clone());
            let engine = self.engine.clone();
            tasks.push(Task::perform(
                async move {
                    let result = if let Some(engine) = engine {
                        engine
                            .inspect_torrent(source, Vec::new(), token)
                            .await
                            .map_err(|error| error.to_string())
                    } else if let TorrentSource::File(path) = source {
                        tokio::task::spawn_blocking(move || {
                            let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
                            ruscello_engine::inspect_torrent_bytes(&bytes)
                                .map_err(|error| error.to_string())
                        })
                        .await
                        .unwrap_or_else(|error| Err(error.to_string()))
                    } else {
                        Err("Engine not started".to_owned())
                    };
                    (key, result)
                },
                |(key, result)| Message::TorrentInspected(key, result),
            ));
        }
        Task::batch(tasks)
    }

    fn selected_is_torrent(&self) -> bool {
        self.queue
            .selected
            .and_then(|id| self.queue.downloads.get(&id))
            .is_some_and(|download| matches!(download.source, Source::Torrent(_)))
    }

    fn refresh_torrent_details(&mut self) -> Task<Message> {
        if self.details_in_flight {
            return Task::none();
        }
        let (Some(engine), Some(id)) = (self.engine.clone(), self.queue.selected) else {
            return Task::none();
        };
        if !self
            .queue
            .downloads
            .get(&id)
            .is_some_and(|download| matches!(download.source, Source::Torrent(_)))
        {
            return Task::none();
        }
        self.details_in_flight = true;
        Task::perform(
            async move { (id, engine.torrent_details(id).await.ok().flatten()) },
            |(id, details)| Message::TorrentDetails(id, details),
        )
    }

    fn run_probes(&mut self) -> Task<Message> {
        let Some(engine) = self.engine.clone() else {
            return Task::none();
        };
        let mut tasks = Vec::new();
        while self.in_flight < 4 {
            let Some(url) = self.pending_probes.pop_front() else {
                break;
            };
            if self.probe_tokens.contains_key(&url) {
                self.pending_probes.push_back(url);
                break;
            }
            self.in_flight += 1;
            let cancellation = CancellationToken::new();
            self.probe_tokens.insert(url.clone(), cancellation.clone());
            let engine = engine.clone();
            tasks.push(Task::perform(
                async move {
                    let preview = add::probe(engine, url.clone(), cancellation).await;
                    (url, preview)
                },
                |(url, preview)| Message::Probe(url, preview),
            ));
        }
        Task::batch(tasks)
    }

    fn auto_accept_hosters(&mut self) -> Task<Message> {
        if self.preferences.auto_accept_hosters
            && self.add.as_ref().is_some_and(|dialog| {
                dialog.can_submit()
                    && !dialog.paused
                    && !dialog.entries.is_empty()
                    && dialog.entries.iter().all(|entry| {
                        matches!(entry, Input::Http(url)
                        if matches!(dialog.previews.get(url), Some(add::Probe::Hoster(_))))
                    })
            })
        {
            return self.interaction(Message::SubmitAdd);
        }
        Task::none()
    }

    fn sync_details_after_selection(&mut self) -> Task<Message> {
        if self.preferences.details && self.selected_is_torrent() {
            self.refresh_torrent_details()
        } else {
            Task::none()
        }
    }

    pub(crate) fn all_visible_selected(&self) -> bool {
        let mut count = 0usize;
        for row in &self.queue.rows {
            if let queue::ListRow::Download(id) = row {
                count += 1;
                if !self.selection.contains(id) {
                    return false;
                }
            }
        }
        count > 0
    }

    fn select_all_visible(&mut self) {
        self.selection = self
            .queue
            .rows
            .iter()
            .filter_map(|row| match row {
                queue::ListRow::Download(id) => Some(*id),
                _ => None,
            })
            .collect();
        self.queue.selected = self.selection.iter().next().copied();
        if !self.detail_tab.allowed(self.selected_is_torrent()) {
            self.detail_tab = DetailTab::General;
        }
    }

    fn update_row_drag(&mut self) {
        let Some(mut drag) = self.row_drag.take() else {
            return;
        };
        let rows_len = self.queue.rows.len();
        if rows_len == 0 {
            return;
        }
        let dy = (self.cursor.y - drag.origin.y) + (self.offset - drag.start_offset);
        let hovered_row = self.hovered.and_then(|id| {
            self.queue
                .rows
                .iter()
                .position(|row| matches!(row, queue::ListRow::Download(item) if *item == id))
        });
        if !drag.moved && dy.abs() <= 4.0 && hovered_row.is_none_or(|row| row == drag.anchor_row) {
            self.row_drag = Some(drag);
            return;
        }
        drag.moved = true;
        let target_row = hovered_row.unwrap_or_else(|| {
            let step = (dy / queue::ROW_HEIGHT).round() as isize;
            (drag.anchor_row as isize + step).clamp(0, rows_len.saturating_sub(1) as isize) as usize
        });
        let from = drag.anchor_row.min(target_row);
        let to = drag.anchor_row.max(target_row);
        self.selection = drag.base_selection.clone();
        let mut last = None;
        for row in &self.queue.rows[from..=to] {
            if let queue::ListRow::Download(id) = row {
                self.selection.insert(*id);
                last = Some(*id);
            }
        }
        if let Some(id) = last {
            self.queue.selected = Some(id);
        }
        if self
            .torrent_details
            .as_ref()
            .is_some_and(|(current, _)| self.queue.selected != Some(*current))
        {
            self.torrent_details = None;
            self.details_in_flight = false;
        }
        if !self.detail_tab.allowed(self.selected_is_torrent()) {
            self.detail_tab = DetailTab::General;
        }
        self.row_drag = Some(drag);
    }

    fn clamp_text_menu_pos(&self, point: Point) -> Point {
        let max_x = (self.window_size.width - 176.0).max(8.0);
        let max_y = (self.window_size.height - 196.0).max(8.0);
        Point::new(point.x.clamp(8.0, max_x), point.y.clamp(8.0, max_y))
    }

    pub(crate) fn text_menu_capabilities(&self, target: TextTarget) -> (bool, bool, bool) {
        if target == TextTarget::AddEditor {
            let has_selection = self.editor.selection().is_some();
            let has_text = !self.editor.text().is_empty();
            return (
                has_selection || has_text,
                has_selection || has_text,
                has_text,
            );
        }
        let has_text = !self.read_text_target(target).is_empty();
        let can_copy = has_text && !target.is_secret();
        (can_copy, can_copy, has_text)
    }

    fn run_text_menu(&mut self, action: TextMenuAction) -> Task<Message> {
        let Some((target, _)) = self.text_menu.take() else {
            return Task::none();
        };
        let focus = operation::focus(target.widget_id());
        match action {
            TextMenuAction::SelectAll => {
                self.text_selected_all = Some(target);
                if target == TextTarget::AddEditor {
                    self.editor.perform(text_editor::Action::SelectAll);
                    return focus;
                }
                Task::batch([focus, operation::select_all(target.widget_id())])
            }
            TextMenuAction::Copy => {
                self.text_selected_all = None;
                if target.is_secret() {
                    return focus;
                }
                let text = if target == TextTarget::AddEditor {
                    self.editor
                        .selection()
                        .unwrap_or_else(|| self.editor.text())
                } else {
                    self.read_text_target(target)
                };
                if text.is_empty() {
                    return focus;
                }
                Task::batch([clipboard::write(text), focus])
            }
            TextMenuAction::Cut => {
                self.text_selected_all = None;
                if target.is_secret() {
                    return focus;
                }
                if target == TextTarget::AddEditor {
                    let has_sel = self.editor.selection().is_some();
                    let copied = self
                        .editor
                        .selection()
                        .unwrap_or_else(|| self.editor.text());
                    if copied.is_empty() {
                        return focus;
                    }
                    if has_sel {
                        self.editor
                            .perform(text_editor::Action::Edit(text_editor::Edit::Delete));
                    } else {
                        self.editor = text_editor::Content::new();
                    }
                    let text_now = self.editor.text();
                    if let Some(dialog) = &mut self.add {
                        dialog.text = text_now;
                    }
                    return Task::batch([clipboard::write(copied), self.refresh_add(), focus]);
                }
                let copied = self.read_text_target(target);
                if copied.is_empty() {
                    return focus;
                }
                let write = self.write_text_target(target, String::new());
                Task::batch([clipboard::write(copied), write, focus])
            }
            TextMenuAction::Paste => Task::batch([
                focus,
                clipboard::read().map(move |value| Message::TextMenuPaste(target, value)),
            ]),
            TextMenuAction::Clear => {
                self.text_selected_all = None;
                if target == TextTarget::AddEditor {
                    self.editor = text_editor::Content::new();
                    if let Some(dialog) = &mut self.add {
                        dialog.text.clear();
                    }
                    return Task::batch([self.refresh_add(), focus]);
                }
                Task::batch([self.write_text_target(target, String::new()), focus])
            }
        }
    }

    fn paste_into_target(&mut self, target: TextTarget, value: String) -> Task<Message> {
        let replaced_all = self.text_selected_all.take() == Some(target);
        let focus = operation::focus(target.widget_id());
        if target == TextTarget::AddEditor {
            if replaced_all || self.editor.text().is_empty() {
                self.editor = text_editor::Content::with_text(&value);
            } else {
                self.editor
                    .perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                        Arc::new(value),
                    )));
            }
            let text_now = self.editor.text();
            if let Some(dialog) = &mut self.add {
                dialog.text = text_now;
            }
            return Task::batch([self.refresh_add(), focus]);
        }
        let sanitized = value
            .lines()
            .next()
            .unwrap_or_default()
            .trim_end_matches('\r')
            .to_owned();
        if sanitized.is_empty() {
            return focus;
        }
        let next = if replaced_all {
            sanitized
        } else {
            let mut existing = self.read_text_target(target);
            existing.push_str(&sanitized);
            existing
        };
        let write = self.write_text_target(target, next);
        Task::batch([
            write,
            focus,
            operation::move_cursor_to_end(target.widget_id()),
        ])
    }

    fn read_text_target(&self, target: TextTarget) -> String {
        match target {
            TextTarget::AddEditor => self.editor.text(),
            TextTarget::Search => self.queue.search.clone(),
            TextTarget::GrabberSearch => self
                .add
                .as_ref()
                .map(|dialog| dialog.grabber_search.clone())
                .unwrap_or_default(),
            TextTarget::AddConnections => self
                .add
                .as_ref()
                .map(|dialog| dialog.connections.clone())
                .unwrap_or_default(),
            TextTarget::AddChecksum => self
                .add
                .as_ref()
                .map(|dialog| dialog.checksum.clone())
                .unwrap_or_default(),
            TextTarget::CategoryName => self.category_draft.name.clone(),
            TextTarget::CategoryRule => self.category_draft.rule.clone(),
            TextTarget::CookieSite => self.cookie_site.clone(),
            TextTarget::HosterUsername => self.hoster_draft.username.clone(),
            TextTarget::HosterPassword => self.hoster_draft.password.0.clone(),
            TextTarget::LanPassword => self.lan_password.0.clone(),
            TextTarget::TorrentField(field) => match field {
                settings::TorrentField::Port => self.preferences.torrent.port.clone(),
                settings::TorrentField::DownloadLimit => {
                    self.preferences.torrent.download_limit.clone()
                }
                settings::TorrentField::UploadLimit => {
                    self.preferences.torrent.upload_limit.clone()
                }
                settings::TorrentField::Ratio => self.preferences.torrent.seed_ratio.clone(),
                settings::TorrentField::Minutes => self.preferences.torrent.seed_minutes.clone(),
                settings::TorrentField::MaxPeers => self.preferences.torrent.max_peers.clone(),
                settings::TorrentField::MaxGlobalPeers => {
                    self.preferences.torrent.max_global_peers.clone()
                }
                settings::TorrentField::Interface => self.preferences.torrent.interface.clone(),
                settings::TorrentField::Blocklist => self.preferences.torrent.blocklist.clone(),
            },
            TextTarget::SettingNumber(field) => self.settings_draft.fields[field.index()].clone(),
            TextTarget::SidecarPath(kind) => self.sidecar_draft.path_for(kind).to_owned(),
            TextTarget::Automation(field) => {
                let draft = &self.automation_draft;
                match field {
                    AutomationTextField::CompletionCountdown => {
                        draft.completion_countdown_secs.clone()
                    }
                    AutomationTextField::ScheduleName(index) => draft
                        .schedule_rules
                        .get(index)
                        .map(|r| r.name.clone())
                        .unwrap_or_default(),
                    AutomationTextField::ScheduleStart(index) => draft
                        .schedule_rules
                        .get(index)
                        .map(|r| r.start_hhmm.clone())
                        .unwrap_or_default(),
                    AutomationTextField::ScheduleEnd(index) => draft
                        .schedule_rules
                        .get(index)
                        .map(|r| r.end_hhmm.clone())
                        .unwrap_or_default(),
                    AutomationTextField::ArchivePassword => draft.new_archive_password.clone(),
                    AutomationTextField::ExternalExtractor => draft.external_extractor_path.clone(),
                    AutomationTextField::PostCommand => draft.post_download_command.clone(),
                    AutomationTextField::PostTimeout => draft.post_download_timeout_secs.clone(),
                    AutomationTextField::WatchPoll => draft.watch_poll_interval_secs.clone(),
                    AutomationTextField::WatchDir(index) => draft
                        .watch_rules
                        .get(index)
                        .map(|r| r.directory.clone())
                        .unwrap_or_default(),
                    AutomationTextField::WatchCategory(index) => draft
                        .watch_rules
                        .get(index)
                        .map(|r| r.category.clone())
                        .unwrap_or_default(),
                }
            }
        }
    }

    fn write_text_target(&mut self, target: TextTarget, value: String) -> Task<Message> {
        match target {
            TextTarget::AddEditor => Task::none(),
            TextTarget::Search => self.update(Message::Search(value)),
            TextTarget::GrabberSearch => self.update(Message::GrabberSearch(value)),
            TextTarget::AddConnections => self.update(Message::AddConnections(value)),
            TextTarget::AddChecksum => self.update(Message::AddChecksum(value)),
            TextTarget::CategoryName => {
                self.update(Message::CategoryEdit(settings::CategoryEdit::Name, value))
            }
            TextTarget::CategoryRule => {
                self.update(Message::CategoryEdit(settings::CategoryEdit::Rule, value))
            }
            TextTarget::CookieSite => self.update(Message::CookieSite(value)),
            TextTarget::HosterUsername => self.update(Message::HosterUsername(value)),
            TextTarget::HosterPassword => {
                self.update(Message::HosterPassword(settings::LanPassword(value)))
            }
            TextTarget::LanPassword => {
                self.update(Message::LanPassword(settings::LanPassword(value)))
            }
            TextTarget::TorrentField(field) => self.update(Message::TorrentField(field, value)),
            TextTarget::SettingNumber(field) => self.update(Message::SettingNumber(field, value)),
            TextTarget::SidecarPath(kind) => self.update(Message::SidecarCustomPath(kind, value)),
            TextTarget::Automation(field) => {
                let msg = match field {
                    AutomationTextField::CompletionCountdown => {
                        AutomationMsg::CompletionCountdownChanged(value)
                    }
                    AutomationTextField::ScheduleName(index) => {
                        AutomationMsg::ScheduleRuleName(index, value)
                    }
                    AutomationTextField::ScheduleStart(index) => {
                        AutomationMsg::ScheduleRuleStart(index, value)
                    }
                    AutomationTextField::ScheduleEnd(index) => {
                        AutomationMsg::ScheduleRuleEnd(index, value)
                    }
                    AutomationTextField::ArchivePassword => {
                        AutomationMsg::ArchivePasswordInput(value)
                    }
                    AutomationTextField::ExternalExtractor => {
                        AutomationMsg::ExternalExtractorChanged(value)
                    }
                    AutomationTextField::PostCommand => AutomationMsg::PostCommandChanged(value),
                    AutomationTextField::PostTimeout => AutomationMsg::PostTimeoutChanged(value),
                    AutomationTextField::WatchPoll => AutomationMsg::WatchPollChanged(value),
                    AutomationTextField::WatchDir(index) => {
                        AutomationMsg::WatchRuleDirChanged(index, value)
                    }
                    AutomationTextField::WatchCategory(index) => {
                        AutomationMsg::WatchRuleCategoryChanged(index, value)
                    }
                };
                self.update(Message::Automation(msg))
            }
        }
    }

    fn select(&mut self, id: DownloadId) {
        self.menu = None;
        if self.modifiers.shift()
            && let Some(anchor) = self.queue.selected
        {
            let range = self
                .queue
                .rows
                .iter()
                .filter_map(|row| match row {
                    queue::ListRow::Download(id) => Some(*id),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if let (Some(first), Some(last)) = (
                range.iter().position(|item| *item == anchor),
                range.iter().position(|item| *item == id),
            ) {
                if !self.modifiers.command() && !self.modifiers.control() {
                    self.selection.clear();
                }
                self.selection
                    .extend(range[first.min(last)..=first.max(last)].iter().copied());
            }
        } else if self.modifiers.command() || self.modifiers.control() {
            if !self.selection.remove(&id) {
                self.selection.insert(id);
            }
        } else {
            self.selection.clear();
            self.selection.insert(id);
        }
        self.queue.selected = self
            .selection
            .contains(&id)
            .then_some(id)
            .or_else(|| self.selection.iter().next().copied());
        if self
            .torrent_details
            .as_ref()
            .is_some_and(|(current, _)| self.queue.selected != Some(*current))
        {
            self.torrent_details = None;
            self.details_in_flight = false;
        }
        if !self.detail_tab.allowed(self.selected_is_torrent()) {
            self.detail_tab = DetailTab::General;
        }
    }

    fn shortcut(&mut self, shortcut: Shortcut) -> Task<Message> {
        match shortcut {
            Shortcut::Escape if self.text_menu.take().is_some() => Task::none(),
            Shortcut::Escape if self.remove.is_some() => self.interaction(Message::CancelRemove),
            Shortcut::Escape if self.add.is_some() => self.interaction(Message::CloseAdd),
            Shortcut::Escape if self.menu.take().is_some() => Task::none(),
            Shortcut::Escape if self.settings => self.update(Message::Settings(false)),
            Shortcut::Add if self.remove.is_none() => self.interaction(Message::OpenAdd),
            Shortcut::Paste if !self.settings && self.add.is_none() && self.remove.is_none() => {
                self.interaction(Message::OpenAdd)
            }
            Shortcut::Search if !self.settings && self.add.is_none() && self.remove.is_none() => {
                operation::focus(view::search_id())
            }
            Shortcut::Settings if self.add.is_none() && self.remove.is_none() => {
                self.update(Message::Settings(true))
            }
            Shortcut::Action(action)
                if !self.settings && self.add.is_none() && self.remove.is_none() =>
            {
                self.row_action(action)
            }
            Shortcut::All if !self.settings && self.add.is_none() && self.remove.is_none() => {
                self.select_all_visible();
                Task::none()
            }
            _ => Task::none(),
        }
    }

    fn row_action(&mut self, action: Action) -> Task<Message> {
        self.menu = None;
        if self.selection.is_empty() {
            return Task::none();
        }
        let selected = self
            .selection
            .iter()
            .filter_map(|id| self.queue.downloads.get(id));
        match action {
            Action::Verify => {
                if let Some(id) = selected
                    .filter(|download| download.status() == Status::WaitingUser)
                    .map(|download| download.id)
                    .next()
                {
                    return self.update(Message::OpenVerification(id));
                }
            }
            Action::Cancel => self.remove = Some((self.selection.iter().copied().collect(), false)),
            Action::OpenFile | Action::OpenFolder => {
                let paths: BTreeSet<_> = selected
                    .filter_map(|download| match action {
                        Action::OpenFile => download.completed_path.clone(),
                        _ => Some(download.destination.clone()),
                    })
                    .collect();
                return Task::perform(
                    actions::open(paths.into_iter().collect()),
                    Message::ActionResult,
                );
            }
            Action::CopyLink => {
                let contents = selected
                    .map(|download| queue::source_text(&download.source))
                    .collect::<Vec<_>>()
                    .join("\n");
                return clipboard::write(contents);
            }
            Action::TogglePause => {
                return self.command(
                    selected
                        .filter_map(|download| {
                            if actions::can_pause(download.status()) {
                                Some(Command::Pause(download.id))
                            } else if actions::can_resume_download(download) {
                                Some(Command::Resume(download.id))
                            } else {
                                None
                            }
                        })
                        .collect(),
                );
            }
            Action::Stop => {
                return self.command(
                    selected
                        .filter(|download| actions::can_stop(download.status()))
                        .map(|download| Command::Stop(download.id))
                        .collect(),
                );
            }
            Action::ForceRecheck => {
                return self.command(
                    selected
                        .filter(|download| actions::can_recheck(download))
                        .map(|download| Command::ForceRecheck(download.id))
                        .collect(),
                );
            }
            Action::Priority(priority) => {
                return self.command(
                    selected
                        .map(|download| Command::Priority(download.id, priority))
                        .collect(),
                );
            }
            Action::MoveUp | Action::MoveDown => {
                let mut order = self.queue.order.clone();
                let mut commands = Vec::new();
                for offset in 0..order.len().saturating_sub(1) {
                    let index = if matches!(action, Action::MoveUp) {
                        offset
                    } else {
                        order.len() - 2 - offset
                    };
                    let (left, right) = (order[index], order[index + 1]);
                    match (
                        self.selection.contains(&left),
                        self.selection.contains(&right),
                        action,
                    ) {
                        (false, true, Action::MoveUp) => {
                            commands.push(Command::Move(right, Some(left)))
                        }
                        (true, false, Action::MoveDown) => {
                            commands.push(Command::Move(left, order.get(index + 2).copied()))
                        }
                        _ => continue,
                    }
                    order.swap(index, index + 1);
                }
                return self.command(commands);
            }
        }
        Task::none()
    }

    fn browser_locale(&self) -> ruscello_engine::BrowserLocale {
        match self.preferences.locale.language() {
            ruscello_platform::language::Language::English => ruscello_engine::BrowserLocale::En,
            ruscello_platform::language::Language::Italian => ruscello_engine::BrowserLocale::It,
        }
    }

    fn command(&self, commands: Vec<Command>) -> Task<Message> {
        if let Some(engine) = self.engine.clone()
            && !commands.is_empty()
        {
            Task::perform(actions::run(engine, commands), Message::ActionResult)
        } else {
            Task::none()
        }
    }

    pub(crate) fn alternate_speed(&self) -> bool {
        self.alternate_speed
    }

    pub(crate) fn can_pause_all(&self) -> bool {
        self.queue
            .downloads
            .values()
            .any(|download| actions::can_pause(download.status()))
    }

    pub(crate) fn can_resume_all(&self) -> bool {
        self.queue
            .downloads
            .values()
            .any(|download| matches!(download.status(), Status::Paused | Status::Stopped))
    }

    pub(crate) fn can_install_update(&self) -> bool {
        !self.booting && !self.closing && self.engine.is_some() && self.update_progress.is_none()
    }

    fn finish_close(&mut self) -> Task<Message> {
        #[cfg(windows)]
        if self.nvidia_busy {
            return Task::none();
        }
        if self.booting || self.saving || self.draining {
            return Task::none();
        }
        if let Some(engine) = self.engine.take() {
            self.draining = true;
            let api = self.api.take();
            self.api_control = None;
            return Task::perform(
                async move {
                    if let Some(api) = api
                        && let Some(handle) = api.lock().await.take()
                    {
                        handle.shutdown().await;
                    }
                    engine
                        .shutdown()
                        .await
                        .inspect_err(
                            |error| tracing::debug!(%error, "Could not stop the queue cleanly"),
                        )
                        .is_ok()
                },
                Message::Stopped,
            );
        }
        iced::exit()
    }

    fn quit(&mut self) -> Task<Message> {
        if self.closing {
            return Task::none();
        }
        self.closing = true;
        window::set_mode(self.window, window::Mode::Hidden).chain(self.finish_close())
    }

    fn show_window(&self) -> Task<Message> {
        window::set_mode(self.window, window::Mode::Windowed)
            .chain(window::minimize(self.window, false))
            .chain(window::gain_focus(self.window))
    }

    fn check_disk(&self) -> Task<Message> {
        Task::perform(
            queue::disk_space(self.destination.clone()),
            Message::DiskSpace,
        )
    }

    fn filter_changed(&mut self) -> Task<Message> {
        self.queue.rebuild();
        self.reset_scroll()
    }

    fn reset_scroll(&mut self) -> Task<Message> {
        self.offset = 0.0;
        operation::scroll_to(view::queue_id(), AbsoluteOffset { x: 0.0, y: 0.0 })
    }

    #[cfg(windows)]
    fn read_nvidia_profile(&mut self) -> Task<Message> {
        self.update_settings(Message::NvidiaProfile(crate::nvidia::Action::Read))
    }

    fn save_preferences(&mut self) -> Task<Message> {
        if self.saving {
            self.dirty = true;
            return Task::none();
        }
        self.saving = true;
        self.dirty = false;
        let preferences = self.preferences.clone();
        let path = self.config.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || preferences.save(&path)
                .inspect_err(|error| tracing::debug!(kind = ?error.kind(), "Could not save desktop preferences"))
                .is_ok()).await.unwrap_or(false)
            },
            Message::Saved,
        )
    }

    pub(crate) fn view(&self, _: window::Id) -> Element<'_, Message> {
        view::main(self)
    }
}

fn view_animation(initial: bool) -> Animation<bool> {
    Animation::new(initial)
        .duration(MOTION_DURATION)
        .easing(iced::animation::Easing::EaseOutCubic)
}

fn i18n_status_key(status: Status) -> &'static str {
    crate::i18n::status(status)
}

fn browser_error(error: &ruscello_engine::EngineError) -> Option<&'static str> {
    use ruscello_engine::{BrowserFailure, EngineError, ResolveError};
    match error {
        EngineError::Resolver(ResolveError::Cancelled) | EngineError::VerificationNotPending => {
            None
        }
        EngineError::Resolver(ResolveError::Browser(BrowserFailure::ProfileInUse)) => {
            Some("browser-profile-busy")
        }
        EngineError::Resolver(ResolveError::Browser(BrowserFailure::Timeout)) => {
            Some("browser-timeout")
        }
        _ => Some("browser-unavailable"),
    }
}

struct DesktopSubscription<T>(window::Id, desktop::Receiver<T>);

impl<T> Hash for DesktopSubscription<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

fn tray_events(
    source: &DesktopSubscription<desktop::Event>,
) -> impl Stream<Item = Message> + use<> {
    use iced::futures::StreamExt;
    desktop::events(&source.1).map(Message::Tray)
}

fn ipc_events(source: &DesktopSubscription<Vec<String>>) -> impl Stream<Item = Message> + use<> {
    use iced::futures::StreamExt;
    desktop::events(&source.1).map(Message::Incoming)
}

struct ApiSubscription {
    window: window::Id,
    control: ApiController,
}

impl Hash for ApiSubscription {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.window.hash(state);
    }
}

fn api_events(source: &ApiSubscription) -> impl Stream<Item = Message> + use<> {
    let receiver = source.control.subscribe();
    stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(event) => return Some((Message::Api(event), receiver)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    })
}

struct QueueSubscription {
    window: window::Id,
    engine: EngineHandle,
}

impl Hash for QueueSubscription {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.window.hash(state);
    }
}

fn queue_events(source: &QueueSubscription) -> impl Stream<Item = Message> + use<> {
    let engine = source.engine.clone();
    let receiver = engine.subscribe();
    stream::unfold(
        (engine, receiver, true),
        |(engine, mut receiver, refresh)| async move {
            if refresh {
                let snapshot = engine
                    .snapshot()
                    .await
                    .inspect_err(|error| tracing::debug!(%error, "Could not refresh the queue"))
                    .ok()
                    .map(Box::new);
                return Some((Message::Snapshot(snapshot), (engine, receiver, false)));
            }
            match receiver.recv().await {
                Ok(event) => {
                    let refresh = matches!(
                        event,
                        EngineEvent::Added(_)
                            | EngineEvent::Removed(_)
                            | EngineEvent::StatusChanged { .. }
                            | EngineEvent::QueueChanged
                    );
                    Some((Message::Event(event), (engine, receiver, refresh)))
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    Some((Message::Noop, (engine, receiver, true)))
                }
                Err(broadcast::error::RecvError::Closed) => None,
            }
        },
    )
}

fn api_theme(appearance: Appearance) -> ApiTheme {
    match appearance {
        Appearance::System => ApiTheme::System,
        Appearance::Light => ApiTheme::Light,
        Appearance::Dark => ApiTheme::Dark,
    }
}
