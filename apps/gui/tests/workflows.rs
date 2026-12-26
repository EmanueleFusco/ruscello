use iced::{Point, Size, Theme, futures::StreamExt, widget::text_editor, window};
use iced_test::{
    Simulator,
    runtime::{Action, task},
};
use ruscello_core::{Download, DownloadId, PackageId, Source, Status, TorrentSource};
use ruscello_engine::{
    DlcKeyService, EngineEvent, EngineHandle, EngineOptions, PostProcessStage,
    QueueCompletionAction, ScheduleDecision, SidecarEndpoints, SidecarKind, TorrentDetailsSnapshot,
    TorrentFilePriority, TorrentFileProgress, TorrentPeerInfo, TorrentPeerState,
    TorrentPeerTransport, TorrentPieceMap, TorrentRuntimeProgress, TorrentSessionTelemetry,
    TorrentSettings, TorrentTrackerInfo, TorrentTrackerStatus, WatchProcessedBehavior,
};
use ruscello_testkit::{FileSpec, FtpServerOptions, MockFtpServer, Reply, TestServer};

use crate::{
    actions::Action as RowAction,
    app::{
        App, AutomationMsg, DETAILS_COLLAPSED_HEIGHT, DetailTab, Message, TextMenuAction,
        TextTarget,
    },
    desktop::{Receiver, Startup},
    i18n::Strings,
    preferences::{Locale, Preferences},
    settings::{Page, TorrentField},
};

fn receiver<T>() -> Receiver<T> {
    std::sync::Arc::new(tokio::sync::Mutex::new(tokio::sync::mpsc::channel(1).1))
}

fn app(temp: &tempfile::TempDir) -> anyhow::Result<App> {
    app_with_preferences(
        temp,
        Preferences {
            locale: Locale::English,
            ..Preferences::default()
        },
    )
}

fn app_with_preferences(temp: &tempfile::TempDir, preferences: Preferences) -> anyhow::Result<App> {
    let (app, _) = App::boot(
        preferences,
        temp.path().join("gui.json"),
        temp.path().join("queue.db"),
        temp.path().join("downloads"),
        false,
        Strings::new(Locale::English)?,
        Startup {
            tray: receiver(),
            ipc: receiver(),
            inputs: Vec::new(),
        },
    );
    Ok(app)
}

fn simulator(app: &App) -> Simulator<'_, Message, Theme, iced::Renderer> {
    simulator_at(app, Size::new(1120.0, 720.0))
}

fn simulator_at(app: &App, size: Size) -> Simulator<'_, Message, Theme, iced::Renderer> {
    Simulator::with_size(
        iced::Settings {
            default_font: iced::Font::with_name("Inter Variable"),
            default_text_size: iced::Pixels(14.0),
            fonts: vec![
                (&include_bytes!("../assets/Inter-Regular.ttf")[..]).into(),
                crate::icons::FONT.into(),
            ],
            ..iced::Settings::default()
        },
        size,
        app.view(window::Id::unique()),
    )
}

fn click(app: &App, label: &str) -> anyhow::Result<Message> {
    let mut ui = simulator(app);
    ui.click(label)?;
    ui.into_messages()
        .last()
        .ok_or_else(|| anyhow::anyhow!("No message from {label}"))
}

async fn task_messages(task: iced::Task<Message>) -> Vec<Message> {
    let Some(mut actions) = task::into_stream(task) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    while let Some(action) = actions.next().await {
        if let Action::Output(message) = action {
            messages.push(message);
        }
    }
    messages
}

async fn apply(app: &mut App, message: Message) {
    let mut pending = std::collections::VecDeque::from([message]);
    while let Some(message) = pending.pop_front() {
        pending.extend(task_messages(app.update(message)).await);
    }
}

#[tokio::test]
async fn saves_localized_connection_presets_and_the_independent_host_override() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let options = EngineOptions::new(temp.path().join("queue.db"), temp.path().join("downloads"));
    let engine = EngineHandle::start(options.clone()).await?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    let initial = engine.snapshot().await?;
    let initial_limits = initial.limits;
    apply(&mut app, Message::Snapshot(Some(Box::new(initial)))).await;
    apply(&mut app, Message::Settings(true)).await;
    apply(&mut app, Message::SettingsPage(Page::Downloads)).await;
    let selection = click(&app, "Large files (5 / 32 / 16)")?;
    apply(&mut app, selection).await;
    assert_eq!(engine.snapshot().await?.limits, initial_limits);
    apply(&mut app, Message::Locale(Locale::Italian)).await;
    assert!(
        simulator(&app)
            .find("File di grandi dimensioni (5 / 32 / 16)")
            .is_ok()
    );
    apply(
        &mut app,
        Message::SettingNumber(crate::settings::Number::PerDownload, "50".into()),
    )
    .await;
    assert!(simulator(&app).find("Personalizzato").is_ok());
    assert!(
        simulator(&app)
            .find("HTTP diretto usa al massimo 32 connessioni per file.")
            .is_ok()
    );
    assert!(
        simulator(&app)
            .find("Code FuckingFast di grandi dimensioni (100 per host / 32 per file)")
            .is_ok()
    );
    apply(&mut app, Message::FuckingFastBatch(true)).await;
    apply(&mut app, Message::SaveLimits).await;
    let saved = engine.snapshot().await?.limits;
    assert_eq!(saved.concurrent_downloads.get(), 5);
    assert_eq!(saved.connections_per_host.get(), 32);
    assert_eq!(saved.connections_per_download.get(), 50);
    assert!(saved.fuckingfast_batch);
    engine.shutdown().await?;
    let reopened = EngineHandle::start(options).await?;
    assert_eq!(reopened.snapshot().await?.limits, saved);
    reopened.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn adds_pauses_resumes_and_removes_a_loopback_download() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    let server = TestServer::start().await?;
    let file = server.file(
        FileSpec::random(11, 2 * 1024 * 1024)
            .ranges(true)
            .throttle_per_conn(32 * 1024),
    );
    let engine = EngineHandle::start(EngineOptions::new(
        temp.path().join("queue.db"),
        temp.path().join("downloads"),
    ))
    .await?;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;
    let message = click(&app, "Add")?;
    let _ = app.update(message);
    let edit = app.update(Message::EditAdd(text_editor::Action::Edit(
        text_editor::Edit::Paste(std::sync::Arc::new(file.url().to_string())),
    )));
    for message in task_messages(edit).await {
        apply(&mut app, message).await;
    }
    let _ = app.update(Message::StartImmediately(false));
    let _ = app.update(Message::AddConnections("2".into()));
    let message = click(&app, "Add")?;
    apply(&mut app, message).await;
    let snapshot = engine.snapshot().await?;
    let id = snapshot
        .downloads
        .first()
        .map(|download| download.id)
        .ok_or_else(|| anyhow::anyhow!("Download was not queued"))?;
    assert_eq!(snapshot.downloads[0].status(), Status::Paused);
    assert_eq!(
        snapshot.downloads[0]
            .max_connections
            .map(std::num::NonZeroUsize::get),
        Some(2)
    );
    apply(&mut app, Message::Snapshot(Some(Box::new(snapshot)))).await;
    let name = crate::queue::display_name(&engine.snapshot().await?.downloads[0]);
    assert!(simulator(&app).find(name.as_str()).is_ok());
    let _ = app.update(Message::Select(id));
    apply(&mut app, Message::RowAction(RowAction::TogglePause)).await;
    let snapshot = engine.snapshot().await?;
    assert_ne!(snapshot.downloads[0].status(), Status::Paused);
    apply(&mut app, Message::Snapshot(Some(Box::new(snapshot)))).await;
    apply(&mut app, Message::RowAction(RowAction::TogglePause)).await;
    let snapshot = engine.snapshot().await?;
    assert_eq!(snapshot.downloads[0].status(), Status::Paused);
    apply(&mut app, Message::Snapshot(Some(Box::new(snapshot)))).await;
    let _ = app.update(Message::RowAction(RowAction::Cancel));
    assert!(
        simulator(&app)
            .find("Also delete downloaded and partial files")
            .is_ok()
    );
    let message = click(&app, "Remove")?;
    apply(&mut app, message).await;
    assert!(engine.snapshot().await?.downloads.is_empty());
    engine.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn filters_and_switches_the_view_language_without_restarting() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    let id = DownloadId(1);
    let mut download = Download::new(
        id,
        Source::Http {
            url: "https://example.test/fixture.zip".into(),
        },
        temp.path().to_owned(),
    );
    download.filename = Some("fixture.zip".into());
    app.queue.order.push(id);
    app.queue.downloads.insert(id, download);
    app.queue.rebuild();
    assert!(simulator(&app).find("fixture.zip").is_ok());
    let _ = app.update(Message::Status(crate::queue::StatusFilter::Completed));
    assert!(
        simulator(&app)
            .find("No downloads match the filters.")
            .is_ok()
    );
    let _ = app.update(Message::Status(crate::queue::StatusFilter::Queued));
    assert!(simulator(&app).find("fixture.zip").is_ok());
    let _ = app.update(Message::Settings(true));
    let message = click(&app, "Italiano")?;
    apply(&mut app, message).await;
    assert!(simulator(&app).find("Impostazioni").is_ok());
    assert!(simulator(&app).find("Language").is_err());
    Ok(())
}

#[test]
fn captures_distinct_download_and_settings_snapshots() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    let theme = app.theme(window::Id::unique()).unwrap_or(Theme::Light);
    let path = temp.path().join("download-view.sha256");
    let snapshot = simulator(&app).snapshot(&theme)?;
    assert!(snapshot.matches_hash(&path)?);
    assert!(simulator(&app).snapshot(&theme)?.matches_hash(&path)?);
    let _ = app.update(Message::Settings(true));
    assert!(!simulator(&app).snapshot(&theme)?.matches_hash(&path)?);
    Ok(())
}

#[cfg(windows)]
#[test]
fn nvidia_settings_offer_only_the_action_for_the_current_profile() -> anyhow::Result<()> {
    use crate::nvidia::{Action, Outcome, State};

    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    let _ = app.update(Message::Settings(true));
    let _ = app.update(Message::NvidiaProfileResult(Outcome {
        state: State::External,
        changed: false,
    }));
    let mut ui = simulator(&app);
    assert!(
        ui.find("Fixed refresh rate is already set in the NVIDIA profile.")
            .is_ok()
    );
    assert!(ui.find("Restore previous NVIDIA settings").is_err());
    drop(ui);

    let _ = app.update(Message::NvidiaProfileResult(Outcome {
        state: State::Available,
        changed: false,
    }));
    assert!(matches!(
        click(&app, "Use fixed refresh rate")?,
        Message::NvidiaProfile(Action::Enable)
    ));
    let _ = app.update(Message::NvidiaProfileResult(Outcome {
        state: State::Managed,
        changed: true,
    }));
    assert!(matches!(
        click(&app, "Restore previous NVIDIA settings")?,
        Message::NvidiaProfile(Action::Restore)
    ));
    assert!(
        simulator(&app)
            .find("Restart Ruscello to apply the change.")
            .is_ok()
    );
    Ok(())
}

#[test]
fn switching_tabs_and_settings_pages_keeps_the_layout_still() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    let toolbar = simulator(&app).find("Add")?.bounds();
    let details = simulator(&app).find("Details")?.bounds();
    for (label, expected) in [
        ("Segments", DetailTab::Segments),
        ("Log", DetailTab::Log),
        ("General", DetailTab::General),
    ] {
        let message = click(&app, label)?;
        assert!(matches!(message, Message::DetailTab(tab) if tab == expected));
        let _ = app.update(message);
        let mut ui = simulator(&app);
        assert_eq!(ui.find("Add")?.bounds(), toolbar);
        assert_eq!(ui.find("Details")?.bounds(), details);
        assert!(app.selection_opacity() < 1.0);
    }

    let _ = app.update(Message::Settings(true));
    let heading = simulator(&app).find("Settings")?.bounds();
    let navigation = simulator(&app).find("Downloads")?.bounds();
    let message = click(&app, "Speed")?;
    assert!(matches!(message, Message::SettingsPage(Page::Speed)));
    let _ = app.update(message);
    assert_eq!(simulator(&app).find("Settings")?.bounds(), heading);
    assert_eq!(simulator(&app).find("Downloads")?.bounds(), navigation);
    let _ = app.update(Message::AnimationFrame(
        Instant::now() + Duration::from_millis(200),
    ));
    assert_eq!(app.selection_opacity(), 1.0);

    let _ = app.update(Message::Motion(false));
    let _ = app.update(Message::SettingsPage(Page::General));
    assert_eq!(app.selection_opacity(), 1.0);
    Ok(())
}

#[test]
fn details_header_collapses_and_reopens_even_with_an_empty_queue() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    let expanded = app.details_height();
    let start = Instant::now() + Duration::from_secs(60);
    let _ = app.update(Message::AnimationFrame(start));
    let message = click(&app, "Details")?;
    assert!(matches!(message, Message::ToggleDetails));
    let _ = app.update(message);
    assert!(!app.preferences.details);
    assert_eq!(app.details_height(), expanded);
    assert_eq!(app.details_tabs_opacity(), 1.0);
    let _ = app.update(Message::AnimationFrame(start + Duration::from_millis(32)));
    let initial_opacity = app.details_tabs_opacity();
    assert!(initial_opacity > 0.0 && initial_opacity < 1.0);
    let mut ui = simulator(&app);
    ui.click("Segments")?;
    assert!(
        !ui.into_messages()
            .any(|message| matches!(message, Message::DetailTab(_)))
    );
    let _ = app.update(Message::AnimationFrame(start + Duration::from_millis(64)));
    assert!(app.details_tabs_opacity() > 0.0);
    assert!(app.details_tabs_opacity() < initial_opacity);
    let _ = app.update(Message::AnimationFrame(start + Duration::from_millis(112)));
    assert!(app.details_height() > DETAILS_COLLAPSED_HEIGHT);
    assert_eq!(app.details_tabs_opacity(), 0.0);
    assert!(simulator(&app).find("Segments").is_err());

    let reopened = start + Duration::from_millis(160);
    let _ = app.update(Message::AnimationFrame(reopened));
    assert_eq!(app.details_height(), DETAILS_COLLAPSED_HEIGHT);

    let message = click(&app, "Details")?;
    assert!(matches!(message, Message::ToggleDetails));
    let _ = app.update(message);
    assert!(app.preferences.details);
    assert_eq!(app.details_tabs_opacity(), 0.0);
    let _ = app.update(Message::AnimationFrame(
        reopened + Duration::from_millis(32),
    ));
    assert!(app.details_tabs_opacity() > 0.0 && app.details_tabs_opacity() < 1.0);
    assert!(simulator(&app).find("Segments").is_ok());
    let _ = app.update(Message::Motion(false));
    assert_eq!(app.details_height(), expanded);
    assert_eq!(app.details_tabs_opacity(), 1.0);
    let _ = app.update(click(&app, "Details")?);
    assert_eq!(app.details_height(), DETAILS_COLLAPSED_HEIGHT);
    assert!(simulator(&app).find("Segments").is_err());
    Ok(())
}

#[test]
fn aligns_queue_headers_and_keeps_filenames_visible_at_minimum_width() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    let _ = app.update(Message::Locale(Locale::Italian));
    let id = DownloadId(1);
    let mut download = Download::new(
        id,
        Source::Http {
            url: "https://example.test/fixture.zip".into(),
        },
        temp.path().to_owned(),
    );
    download.filename = Some("fixture.zip".into());
    download.total_bytes = Some(2_048);
    app.queue.order.push(id);
    app.queue.downloads.insert(id, download);
    app.queue.rebuild();

    let mut ui = simulator_at(&app, Size::new(950.0, 490.0));
    let header = ui.find(app.strings.get("size"))?.bounds();
    let value = ui
        .find(app.strings.with("kib", [("value", "2.0".into())]))?
        .bounds();
    assert!((header.x - value.x).abs() <= 1.0);
    let name = ui.find("fixture.zip")?;
    assert!(
        name.visible_bounds()
            .is_some_and(|bounds| bounds.width >= 65.0)
    );
    Ok(())
}

#[test]
fn advanced_add_labels_stay_visible_while_editing_in_italian() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    let _ = app.update(Message::Locale(Locale::Italian));
    let _ = app.update(Message::OpenAdd);
    let _ = app.update(Message::AddAdvanced);
    let _ = app.update(Message::AddConnections("4".into()));
    let _ = app.update(Message::AddChecksum("sha256:1234".into()));
    let _ = app.update(Message::AddBandwidth("1024".into()));
    let mut ui = simulator(&app);
    for (label, value) in [
        ("add-connections", "4"),
        ("checksum", "sha256:1234"),
        ("download-bandwidth", "1"),
    ] {
        let label = ui.find(app.strings.get(label))?;
        assert!(label.visible_bounds().is_some());
        assert!(label.bounds().y < ui.find(value)?.bounds().y);
    }
    Ok(())
}

#[tokio::test]
async fn selects_linkgrabber_targets_and_persists_imported_packages() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    let server = TestServer::start().await?;
    let target = server.file(FileSpec::random(7, 64 * 1024).filename("archive.zip"));
    let url = target.url().to_owned();
    let page = server.route("/index", move |_| {
        ruscello_testkit::Reply::html(format!(
            "<title>Archive</title><a download href=\"{url}\">Download archive</a><a href=\"/login\">Sign in</a>"
        ))
    });
    let container = temp.path().join("Sample.dlc");
    tokio::fs::write(
        &container,
        include_bytes!("../../../crates/resolver/tests/fixtures/sample-2026-11-14.dlc"),
    )
    .await?;
    let endpoint = server.route("/dlcrypt/service.php", |_| {
        ruscello_testkit::Reply::html(include_str!(
            "../../../crates/resolver/tests/fixtures/sample-2026-11-14.rc.xml"
        ))
    });
    let mut options =
        EngineOptions::new(temp.path().join("queue.db"), temp.path().join("downloads"));
    options.dlc_service = Some(DlcKeyService::new(
        ruscello_engine::Url::parse(&endpoint)?,
        None,
    ));
    let engine = EngineHandle::start(options).await?;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;
    apply(&mut app, Message::Incoming(vec![page])).await;
    apply(&mut app, Message::Files(vec![container])).await;
    let dialog = app
        .add
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Add dialog was not open"))?;
    assert_eq!(dialog.selected_links.len(), 2);
    assert_eq!(
        dialog.page_candidates().next().map(|page| page.0),
        Some("Archive")
    );
    let download = click(&app, "Download selected")?;
    apply(&mut app, Message::StartImmediately(false)).await;
    apply(&mut app, download).await;
    let snapshot = engine.snapshot().await?;
    assert_eq!(snapshot.downloads.len(), 2);
    assert!(
        snapshot
            .downloads
            .iter()
            .all(|item| item.status() == Status::Paused && item.package.is_some())
    );
    assert!(
        snapshot
            .packages
            .iter()
            .any(|package| package.name == "Test package")
    );
    assert!(
        snapshot
            .downloads
            .iter()
            .any(|item| item.filename.as_deref() == Some("Sample.zip")
                && item.total_bytes == Some(42))
    );
    assert!(
        snapshot
            .packages
            .iter()
            .any(|package| package.name == "Archive")
    );
    engine.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn deselected_http_candidate_is_not_enqueued_or_transferred() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    let server = TestServer::start().await?;
    let kept = server.file(FileSpec::random(13, 64 * 1024).filename("keep.zip"));
    let skipped = server.file(FileSpec::random(19, 64 * 1024).filename("skip.zip"));
    let (kept_url, skipped_url) = (kept.url().to_owned(), skipped.url().to_owned());
    let page = server.route("/selection", move |_| ruscello_testkit::Reply::html(format!(
        r#"<title>Selection</title><a download href="{kept_url}">Keep</a><a download href="{skipped_url}">Skip</a>"#
    )));
    let dest = temp.path().join("downloads");
    let engine = EngineHandle::start(EngineOptions::new(
        temp.path().join("queue.db"),
        dest.clone(),
    ))
    .await?;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(&mut app, Message::Incoming(vec![page])).await;
    let skipped_url = ruscello_engine::Url::parse(skipped.url())?;
    assert!(
        app.add
            .as_ref()
            .is_some_and(|dialog| dialog.selected_links.contains(&skipped_url))
    );
    apply(&mut app, Message::SelectLink(skipped_url, false)).await;
    let keep = ruscello_engine::Url::parse(kept.url())?;
    apply(&mut app, Message::SelectLink(keep, true)).await;
    assert!(app.add.as_ref().is_some_and(|dialog| dialog.can_submit()));
    let probes = skipped.requests().len();
    apply(&mut app, Message::SubmitAdd).await;
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let snapshot = engine.snapshot().await?;
            assert_eq!(snapshot.downloads.len(), 1);
            if snapshot.downloads[0].status() == Status::Completed {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
    })
    .await??;
    assert!(dest.join("keep.zip").is_file());
    assert!(!dest.join("skip.zip").exists());
    assert_eq!(skipped.requests().len(), probes);
    engine.shutdown().await?;
    Ok(())
}

#[test]
fn preserves_forwarded_links_while_submitting_the_previous_batch() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    let _ = app.update(Message::OpenAdd);
    let dialog = app
        .add
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("Add dialog did not open"))?;
    dialog.submitting = true;
    let url = "https://example.test/next.zip";
    let _ = app.update(Message::Incoming(vec![url.into()]));
    let _ = app.update(Message::Added(true));
    let dialog = app
        .add
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Forwarded link did not open"))?;
    assert_eq!(dialog.text, url);
    assert!(!dialog.submitting);
    Ok(())
}

#[tokio::test]
async fn inspects_selects_files_adds_torrent_and_saves_bittorrent_settings() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let seed_dir = temp.path().join("seed-source").join("bundle");
    std::fs::create_dir_all(&seed_dir)?;
    std::fs::write(seed_dir.join("one.bin"), vec![0x11_u8; 64 * 1024])?;
    std::fs::write(seed_dir.join("two.bin"), vec![0x22_u8; 32 * 1024])?;

    let mut seeder_options =
        EngineOptions::new(temp.path().join("seeder.db"), temp.path().join("seeder-dl"));
    seeder_options.data_dir = Some(temp.path().join("seeder-data"));
    seeder_options.torrent = TorrentSettings::offline_ephemeral();
    let seeder = EngineHandle::start(seeder_options).await?;
    let (torrent_bytes, _, _) = seeder
        .create_and_serve_local_torrent(&seed_dir, Vec::new(), Some(16 * 1024))
        .await?;
    let torrent_path = temp.path().join("bundle.torrent");
    std::fs::write(&torrent_path, &torrent_bytes)?;

    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    let mut client_options =
        EngineOptions::new(temp.path().join("queue.db"), temp.path().join("downloads"));
    client_options.data_dir = Some(temp.path().join("client-data"));
    client_options.torrent = TorrentSettings::offline_ephemeral();
    let engine = EngineHandle::start(client_options).await?;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;

    let open = click(&app, "Add")?;
    let _ = app.update(open);
    let edit = app.update(Message::EditAdd(text_editor::Action::Edit(
        text_editor::Edit::Paste(std::sync::Arc::new(
            torrent_path.to_string_lossy().into_owned(),
        )),
    )));
    for message in task_messages(edit).await {
        apply(&mut app, message).await;
    }

    assert!(simulator(&app).find("one.bin").is_ok());
    assert!(simulator(&app).find("two.bin").is_ok());

    let none_msg = click(&app, "Select none")?;
    apply(&mut app, none_msg).await;
    assert!(
        !app.add
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing add dialog"))?
            .can_submit()
    );

    let all_msg = click(&app, "Select all")?;
    apply(&mut app, all_msg).await;
    let two_msg = click(&app, "two.bin")?;
    apply(&mut app, two_msg).await;

    let add_msg = click(&app, "Add")?;
    apply(&mut app, add_msg).await;
    let snapshot = engine.snapshot().await?;
    let id = snapshot
        .downloads
        .first()
        .map(|download| download.id)
        .ok_or_else(|| anyhow::anyhow!("Torrent download was not queued"))?;
    apply(&mut app, Message::Snapshot(Some(Box::new(snapshot)))).await;
    apply(&mut app, Message::Select(id)).await;

    let details = engine
        .torrent_details(id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Expected torrent details for queued torrent"))?;
    assert_eq!(details.files.len(), 2);
    let one = details
        .files
        .iter()
        .find(|f| f.path.to_string_lossy().ends_with("one.bin"))
        .ok_or_else(|| anyhow::anyhow!("Expected one.bin in torrent details"))?;
    let two = details
        .files
        .iter()
        .find(|f| f.path.to_string_lossy().ends_with("two.bin"))
        .ok_or_else(|| anyhow::anyhow!("Expected two.bin in torrent details"))?;
    let two_index = two.index;
    assert_eq!(one.priority, TorrentFilePriority::Download);
    assert_eq!(two.priority, TorrentFilePriority::Skip);

    let files_tab = click(&app, "Files")?;
    apply(&mut app, files_tab).await;
    assert!(simulator(&app).find("two.bin").is_ok());
    apply(
        &mut app,
        Message::SetTorrentFilePriority(id, two_index, true),
    )
    .await;
    assert!(app.banner.is_none());
    let updated_details = engine
        .torrent_details(id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Expected updated torrent details"))?;
    let updated_two = updated_details
        .files
        .iter()
        .find(|f| f.index == two_index)
        .ok_or_else(|| anyhow::anyhow!("Expected two.bin in updated torrent details"))?;
    assert_eq!(updated_two.priority, TorrentFilePriority::Download);

    apply(&mut app, Message::Settings(true)).await;
    apply(&mut app, Message::SettingsPage(Page::Torrent)).await;
    assert!(simulator(&app).find("Enable DHT").is_ok());
    assert!(
        simulator(&app)
            .find("Maximum peers across all torrents (default 500)")
            .is_ok()
    );
    apply(
        &mut app,
        Message::TorrentField(TorrentField::Port, "invalid".into()),
    )
    .await;
    let save_bad = click(&app, "Save")?;
    apply(&mut app, save_bad).await;
    assert!(
        simulator(&app)
            .find("Check the numeric settings and try again.")
            .is_ok()
    );
    apply(&mut app, Message::Dismiss).await;
    apply(
        &mut app,
        Message::TorrentField(TorrentField::Port, "0".into()),
    )
    .await;
    apply(
        &mut app,
        Message::TorrentField(TorrentField::MaxPeers, "24".into()),
    )
    .await;
    apply(
        &mut app,
        Message::TorrentField(TorrentField::MaxGlobalPeers, "40".into()),
    )
    .await;
    let save_ok = click(&app, "Save")?;
    apply(&mut app, save_ok).await;
    assert!(app.banner.is_none());

    engine.shutdown().await?;
    seeder.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn displays_torrent_status_telemetry_and_contextual_details_tabs() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;

    let torrent_id = DownloadId(10);
    let mut torrent = Download::new(
        torrent_id,
        Source::Torrent(TorrentSource::Magnet(
            "magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=SampleISO".into(),
        )),
        temp.path().to_owned(),
    );
    torrent.filename = Some("SampleISO".into());
    torrent.total_bytes = Some(1_048_576);
    let _ = torrent.transition(Status::Resolving);

    let http_id = DownloadId(11);
    let mut http = Download::new(
        http_id,
        Source::Http {
            url: "https://example.test/archive.zip".into(),
        },
        temp.path().to_owned(),
    );
    http.filename = Some("archive.zip".into());

    app.queue.order.extend([torrent_id, http_id]);
    app.queue.downloads.insert(torrent_id, torrent);
    app.queue.downloads.insert(http_id, http);
    app.queue.rebuild();

    assert!(simulator(&app).find("Fetching metadata").is_ok());

    apply(
        &mut app,
        Message::Event(EngineEvent::TorrentTelemetry(TorrentSessionTelemetry {
            download_speed_bps: 0,
            upload_speed_bps: 4096,
            dht_nodes: Some(42),
            listen_port: Some(6881),
        })),
    )
    .await;
    apply(
        &mut app,
        Message::Event(EngineEvent::TorrentProgress(vec![TorrentRuntimeProgress {
            checking_existing_pieces: false,
            id: torrent_id,
            download_rate_bps: 1024,
            upload_rate_bps: 4096,
            uploaded_bytes: 8192,
            seed_ratio: 1.5,
            seed_elapsed_secs: 60,
            peers_connected: 3,
            peers_total: 8,
            seeders_connected: 2,
            eta_secs: Some(12),
            piece_count: 16,
        }])),
    )
    .await;
    assert!(simulator(&app).find("DHT: 42 nodes").is_ok());

    apply(&mut app, Message::Select(torrent_id)).await;
    apply(
        &mut app,
        Message::TorrentDetails(
            torrent_id,
            Some(TorrentDetailsSnapshot {
                info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                is_private: false,
                seed_ratio: 1.5,
                seed_elapsed_secs: 60,
                uploaded_bytes: 8192,
                download_speed_bps: 1024,
                upload_speed_bps: 4096,
                piece_map: Some(TorrentPieceMap {
                    piece_count: 8,
                    piece_length: 131_072,
                    have_count: 4,
                    have_bitmap: vec![0xF0],
                }),
                files: vec![TorrentFileProgress {
                    index: 0,
                    path: std::path::PathBuf::from("sample.iso"),
                    length: 1_048_576,
                    downloaded_bytes: 524_288,
                    priority: TorrentFilePriority::Download,
                }],
                peers: vec![TorrentPeerInfo {
                    address: "198.51.100.7:51413".into(),
                    client: Some("RuscelloTest/1.0".into()),
                    transport: Some(TorrentPeerTransport::Tcp),
                    state: TorrentPeerState::Live,
                    downloaded_bytes: 524_288,
                    uploaded_bytes: 8192,
                    download_speed_bps: 1024,
                    upload_speed_bps: 4096,
                    errors: 0,
                }],
                trackers: vec![TorrentTrackerInfo {
                    url: "http://tracker.local:6969/announce".into(),
                    protocol: "http".into(),
                    status: TorrentTrackerStatus::Announcing,
                }],
            }),
        ),
    )
    .await;

    assert!(simulator(&app).find("Segments").is_err());
    assert!(simulator(&app).find("Pieces").is_ok());
    assert!(simulator(&app).find("Files").is_ok());
    assert!(simulator(&app).find("Peers").is_ok());
    assert!(simulator(&app).find("Trackers").is_ok());

    apply(&mut app, Message::DetailTab(DetailTab::Pieces)).await;
    assert!(simulator(&app).find("4 / 8 pieces (128.0 KiB)").is_ok());
    apply(&mut app, Message::DetailTab(DetailTab::Files)).await;
    assert!(simulator(&app).find("sample.iso").is_ok());
    apply(&mut app, Message::DetailTab(DetailTab::Peers)).await;
    assert!(simulator(&app).find("198.51.100.7:51413").is_ok());
    apply(&mut app, Message::DetailTab(DetailTab::Trackers)).await;
    assert!(
        simulator(&app)
            .find("http://tracker.local:6969/announce")
            .is_ok()
    );

    apply(&mut app, Message::Menu(torrent_id)).await;
    assert!(simulator(&app).find("Force recheck").is_err());

    if let Some(entry) = app.queue.downloads.get_mut(&torrent_id) {
        let _ = entry.transition(Status::Downloading);
    }
    app.queue.rebuild();
    assert!(simulator(&app).find("Force recheck").is_ok());

    apply(&mut app, Message::Select(http_id)).await;
    assert_eq!(app.detail_tab, DetailTab::General);
    assert!(simulator(&app).find("Segments").is_ok());
    assert!(simulator(&app).find("Peers").is_err());
    apply(&mut app, Message::Menu(http_id)).await;
    assert!(simulator(&app).find("Force recheck").is_err());

    Ok(())
}

#[tokio::test]
async fn shows_verification_action_and_cookie_import_in_both_languages() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    app.preferences.notifications = false;
    let server = TestServer::start().await?;
    let fixture = ruscello_testkit::BrowserFixture::register(&server);
    let engine = EngineHandle::start(EngineOptions::new(
        temp.path().join("queue.db"),
        temp.path().join("downloads"),
    ))
    .await?;
    let mut events = engine.subscribe();
    let id = engine
        .add(ruscello_engine::AddDownload::new(Source::Http {
            url: fixture.protected[0].clone(),
        }))
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if matches!(events.recv().await?, EngineEvent::StatusChanged { id: changed, status: Status::WaitingUser } if changed == id) {
                return Ok::<_, anyhow::Error>(());
            }
        }
    }).await??;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;
    apply(&mut app, Message::Select(id)).await;
    assert!(
        matches!(click(&app, "Open verification")?, Message::OpenVerification(selected) if selected == id)
    );
    apply(&mut app, Message::Locale(Locale::Italian)).await;
    let verify = click(&app, "Apri verifica")?;
    apply(&mut app, verify).await;
    assert_eq!(app.banner, Some("browser-unavailable"));
    let _ = app.update(Message::SettingsPage(Page::Integrations));
    assert_eq!(
        app.strings.get("cookie-import-firefox"),
        "Importa da Firefox"
    );
    apply(&mut app, Message::CookieSite(fixture.protected[0].clone())).await;
    let import = click(&app, "Importa da Firefox")?;
    assert!(matches!(
        import,
        Message::ImportCookies(ruscello_engine::InstalledBrowser::Firefox)
    ));
    assert!(!app.cookie_importing);
    apply(&mut app, import).await;
    assert!(!app.cookie_importing);
    assert_eq!(app.banner, Some("browser-unavailable"));
    apply(&mut app, Message::BrowserHelper(false)).await;
    assert!(!app.preferences.browser_helper);
    apply(&mut app, Message::Settings(false)).await;
    let verify = click(&app, "Apri verifica")?;
    apply(&mut app, verify).await;
    assert_eq!(app.banner, Some("browser-disabled"));
    engine.shutdown().await?;
    Ok(())
}

fn click_in(app: &App, size: Size, label: &str) -> anyhow::Result<Message> {
    let mut ui = simulator_at(app, size);
    ui.click(label)?;
    ui.into_messages()
        .last()
        .ok_or_else(|| anyhow::anyhow!("No message from {label}"))
}

fn create_gui_mock_ytdlp(
    dir: &std::path::Path,
    ep1_url: &str,
    ep2_url: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let playlist_json = serde_json::json!({
        "_type": "playlist",
        "title": "Season Alpha",
        "entries": [
            {
                "id": "ep1",
                "title": "Episode 1",
                "webpage_url": ep1_url,
                "url": ep1_url,
                "ext": "mp4",
                "duration": 90
            },
            {
                "id": "ep2",
                "title": "Episode 2",
                "webpage_url": ep2_url,
                "url": ep2_url,
                "ext": "mp4",
                "duration": 120
            }
        ]
    });
    let json_path = dir.join("playlist.json");
    std::fs::write(&json_path, serde_json::to_vec(&playlist_json)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join("mock-ytdlp.sh");
        let script = format!(
            "#!/bin/sh\n\
            for arg in \"$@\"; do\n\
              if [ \"$arg\" = \"--version\" ]; then\n\
                echo \"2026.05.01-mock\"\n\
                exit 0\n\
              fi\n\
              if [ \"$arg\" = \"-J\" ] || [ \"$arg\" = \"--dump-single-json\" ]; then\n\
                cat \"{}\"\n\
                exit 0\n\
              fi\n\
            done\n\
            exit 0\n",
            json_path.display()
        );
        std::fs::write(&path, script)?;
        let mut perms = std::fs::metadata(&path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms)?;
        Ok(path)
    }
    #[cfg(windows)]
    {
        let path = dir.join("mock-ytdlp.cmd");
        let script = format!(
            "@echo off\r\n\
            echo %* | findstr /C:\"--version\" >nul && (echo 2026.05.01-mock & exit /b 0)\r\n\
            echo %* | findstr /C:\"-J\" >nul && (type \"{}\" & exit /b 0)\r\n\
            echo %* | findstr /C:\"--dump-single-json\" >nul && (type \"{}\" & exit /b 0)\r\n\
            exit /b 0\r\n",
            json_path.display(),
            json_path.display()
        );
        std::fs::write(&path, script)?;
        Ok(path)
    }
}

#[tokio::test]
async fn inspects_hls_formats_and_downloads_selected_quality() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    app.preferences.notifications = false;
    let server = TestServer::start().await?;
    server.route("/hls/720.ts", |_| {
        Reply::bytes("video/mp2t", b"720_BYTES".to_vec())
    });
    server.route("/hls/480.ts", |_| {
        Reply::bytes("video/mp2t", b"480_SELECTED_STREAM".to_vec())
    });
    server.route("/hls/720.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n/hls/720.ts\n#EXT-X-ENDLIST\n"
                .to_vec(),
        )
    });
    server.route("/hls/480.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n/hls/480.ts\n#EXT-X-ENDLIST\n"
                .to_vec(),
        )
    });
    let master_url = server.route("/hls/demo_video.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1500000,RESOLUTION=1280x720\n/hls/720.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=854x480\n/hls/480.m3u8\n"
                .to_vec(),
        )
    });

    let engine = EngineHandle::start(EngineOptions::new(
        temp.path().join("queue.db"),
        temp.path().join("downloads"),
    ))
    .await?;
    let mut events = engine.subscribe();
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;

    apply(&mut app, Message::Incoming(vec![master_url.clone()])).await;
    assert!(simulator(&app).find("demo_video").is_ok());
    assert!(simulator(&app).find("HLS · demo_video.ts").is_ok());
    let pick_480 = click_in(&app, Size::new(1120.0, 900.0), "480p (0.8 Mbps)")?;
    apply(&mut app, pick_480).await;

    let submit = click(&app, "Add")?;
    apply(&mut app, submit).await;

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if matches!(
                events.recv().await?,
                EngineEvent::StatusChanged {
                    status: Status::Completed,
                    ..
                }
            ) {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;

    let snapshot = engine.snapshot().await?;
    assert_eq!(snapshot.downloads.len(), 1);
    let dl = &snapshot.downloads[0];
    assert_eq!(dl.file_type, Some(ruscello_core::FileType::Video));
    let completed = dl
        .completed_path
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing completed HLS file"))?;
    assert_eq!(std::fs::read(completed)?, b"480_SELECTED_STREAM");

    apply(&mut app, Message::Locale(Locale::Italian)).await;
    assert_eq!(app.strings.get("media-format-best"), "Migliore");
    engine.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn manages_sidecars_and_ytdlp_playlists_in_both_languages() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    app.preferences.notifications = false;

    let server = TestServer::start().await?;
    let payload = b"MOCK_YTDLP_BINARY_BYTES\n".to_vec();
    let digest = "b2a99f5f3ce5e36005734dba8031a1656192fbf468573da23bd957e32cfd2e74";
    let bin_url = server.route("/ytdlp/bin", move |_| {
        Reply::bytes("application/octet-stream", payload.clone())
    });
    let sums_url = server.route("/ytdlp/SHA2-256SUMS", move |_| {
        Reply::bytes(
            "text/plain",
            format!(
                "{digest}  yt-dlp_linux\n\
                {digest}  yt-dlp_linux_aarch64\n\
                {digest}  yt-dlp.exe\n\
                {digest}  yt-dlp_macos\n\
                {digest}  yt-dlp\n"
            )
            .into_bytes(),
        )
    });
    let release_json = serde_json::json!({
        "tag_name": "2026.05.01",
        "assets": [
            { "name": "SHA2-256SUMS", "browser_download_url": sums_url },
            { "name": "yt-dlp_linux", "browser_download_url": bin_url },
            { "name": "yt-dlp_linux_aarch64", "browser_download_url": bin_url },
            { "name": "yt-dlp.exe", "browser_download_url": bin_url },
            { "name": "yt-dlp_macos", "browser_download_url": bin_url },
            { "name": "yt-dlp", "browser_download_url": bin_url }
        ]
    });
    let release_url = server.route("/ytdlp/latest", move |_| {
        Reply::bytes(
            "application/json",
            serde_json::to_vec(&release_json).unwrap_or_default(),
        )
    });

    server.route("/ep1.ts", |_| {
        Reply::bytes("video/mp2t", b"EP1_STREAM".to_vec())
    });
    server.route("/ep2.ts", |_| {
        Reply::bytes("video/mp2t", b"EP2_STREAM".to_vec())
    });
    let ep1_url = server.route("/ep1.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n/ep1.ts\n#EXT-X-ENDLIST\n".to_vec(),
        )
    });
    let ep2_url = server.route("/ep2.m3u8", |_| {
        Reply::bytes(
            "application/vnd.apple.mpegurl",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n/ep2.ts\n#EXT-X-ENDLIST\n".to_vec(),
        )
    });
    let playlist_url = server.route("/watch?list=season-alpha", |_| {
        Reply::html("<title>Season Alpha</title><p>Video playlist page</p>")
    });
    let mock_ytdlp = create_gui_mock_ytdlp(temp.path(), &ep1_url, &ep2_url)?;

    let mut options =
        EngineOptions::new(temp.path().join("queue.db"), temp.path().join("downloads"));
    options.data_dir = Some(temp.path().to_path_buf());
    options.sidecar_endpoints = Some(SidecarEndpoints {
        ytdlp_release_url: release_url,
        ..SidecarEndpoints::default()
    });
    let engine = EngineHandle::start(options).await?;
    let mut events = engine.subscribe();
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;

    apply(&mut app, Message::Settings(true)).await;
    apply(&mut app, Message::SettingsPage(Page::Integrations)).await;
    let tall = Size::new(1120.0, 1600.0);
    assert!(
        simulator_at(&app, tall)
            .find("Enable consent above to allow automatic download")
            .is_ok()
    );

    let consent = click_in(
        &app,
        tall,
        "Allow Ruscello to download and manage official yt-dlp releases",
    )?;
    apply(&mut app, consent).await;
    assert!(app.preferences.sidecars.ytdlp_consent);

    let install = click_in(&app, tall, "Install yt-dlp")?;
    apply(&mut app, install).await;
    let status = engine.sidecar_status().await?;
    assert!(status.ytdlp.installed);

    let autoupdate = click_in(&app, tall, "Automatically check for yt-dlp updates")?;
    apply(&mut app, autoupdate).await;
    assert!(app.preferences.sidecars.ytdlp_auto_update);

    apply(&mut app, Message::Locale(Locale::Italian)).await;
    assert!(simulator_at(&app, tall).find("Salva percorsi").is_ok());
    apply(&mut app, Message::Locale(Locale::English)).await;

    apply(
        &mut app,
        Message::SidecarCustomPath(SidecarKind::YtDlp, mock_ytdlp.display().to_string()),
    )
    .await;
    let save_paths = click_in(&app, tall, "Save paths")?;
    apply(&mut app, save_paths).await;
    assert!(
        simulator_at(&app, tall)
            .find("Ready (2026.05.01-mock)")
            .is_ok()
    );
    apply(&mut app, Message::Settings(false)).await;

    apply(&mut app, Message::Incoming(vec![playlist_url])).await;
    let add_tall = Size::new(1120.0, 1000.0);
    assert!(simulator_at(&app, add_tall).find("1. Episode 1").is_ok());
    assert!(simulator_at(&app, add_tall).find("2. Episode 2").is_ok());

    let uncheck_ep2 = click_in(&app, add_tall, "2. Episode 2")?;
    apply(&mut app, uncheck_ep2).await;
    let submit = click(&app, "Add")?;
    apply(&mut app, submit).await;

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if matches!(
                events.recv().await?,
                EngineEvent::StatusChanged {
                    status: Status::Completed,
                    ..
                }
            ) {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await??;

    let snapshot = engine.snapshot().await?;
    assert!(
        snapshot
            .packages
            .iter()
            .any(|package| package.name == "Season Alpha")
    );
    assert_eq!(snapshot.downloads.len(), 1);
    let completed = snapshot.downloads[0]
        .completed_path
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing completed playlist episode"))?;
    assert_eq!(std::fs::read(completed)?, b"EP1_STREAM");

    engine.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn lan_webui_settings_display_qr_auth_and_live_toggle() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;

    let mut options =
        EngineOptions::new(temp.path().join("queue.db"), temp.path().join("downloads"));
    options.data_dir = Some(temp.path().to_path_buf());
    let engine = EngineHandle::start(options).await?;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;

    let free_port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();

    apply(&mut app, Message::Settings(true)).await;
    apply(&mut app, Message::SettingsPage(Page::Integrations)).await;
    let tall = Size::new(1120.0, 1600.0);
    assert!(
        simulator_at(&app, tall)
            .find("Remote LAN control is turned off.")
            .is_ok()
    );
    assert!(simulator_at(&app, tall).find("lan-pending").is_err());

    apply(&mut app, Message::Locale(Locale::Italian)).await;
    assert!(
        simulator_at(&app, tall)
            .find("Il controllo remoto LAN è disattivato.")
            .is_ok()
    );
    apply(&mut app, Message::Locale(Locale::English)).await;

    apply(
        &mut app,
        Message::SettingNumber(crate::settings::Number::Port, free_port.to_string()),
    )
    .await;
    let save_limits = click_in(&app, tall, "Save")?;
    apply(&mut app, save_limits).await;

    apply(
        &mut app,
        Message::LanPassword(crate::settings::LanPassword("pin-9876".into())),
    )
    .await;
    let save_pw = click_in(&app, tall, "Save password")?;
    apply(&mut app, save_pw).await;
    assert!(app.lan_password_hash.is_some());

    let toggle_lan = click_in(&app, tall, "Enable remote control on the local network")?;
    apply(&mut app, toggle_lan).await;

    let lan_url = match &app.lan_status {
        ruscello_api::LanStatus::Active { display_url, .. } => display_url.clone(),
        other => anyhow::bail!("expected active LAN listener, got {other:?}"),
    };
    let expected_status = format!("Listening on LAN at {lan_url}");
    assert!(
        simulator_at(&app, tall)
            .find(expected_status.as_str())
            .is_ok()
    );
    assert!(
        simulator_at(&app, tall)
            .find("Scan this QR code on your phone or tablet on the same Wi-Fi network.")
            .is_ok()
    );

    let lan_base = format!("http://127.0.0.1:{free_port}");
    let client = reqwest::Client::builder().cookie_store(true).build()?;
    let html = client
        .get(format!("{lan_base}/"))
        .send()
        .await?
        .text()
        .await?;
    assert!(html.contains("Ruscello Remote"));

    let unauth = client
        .get(format!("{lan_base}/api/v1/queue"))
        .send()
        .await?;
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let login = client
        .post(format!("{lan_base}/api/v1/auth/login"))
        .json(&serde_json::json!({ "password": "pin-9876" }))
        .send()
        .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);

    let mut api_rx = app
        .api_control
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing api_control"))?
        .subscribe();

    let alt_resp = client
        .post(format!("{lan_base}/api/v1/speed/alternate"))
        .json(&serde_json::json!({ "enabled": true }))
        .send()
        .await?;
    assert_eq!(alt_resp.status(), reqwest::StatusCode::OK);

    let alt_event = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Ok(event @ ruscello_api::ApiEvent::AlternateSpeedChanged(_)) =
                api_rx.recv().await
            {
                return Ok::<_, anyhow::Error>(event);
            }
        }
    })
    .await??;
    apply(&mut app, Message::Api(alt_event)).await;
    assert!(app.alternate_speed());

    let disable_auth = click_in(&app, tall, "Require a password")?;
    apply(&mut app, disable_auth).await;
    let anon_client = reqwest::Client::new();
    let q_resp = anon_client
        .get(format!("{lan_base}/api/v1/queue"))
        .send()
        .await?;
    assert_eq!(q_resp.status(), reqwest::StatusCode::OK);

    apply(&mut app, Message::Close).await;
    assert!(!temp.path().join("local-api.json").exists());
    Ok(())
}

#[tokio::test]
async fn one_click_extension_pairing_forwards_linkgrabber_and_revokes() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;

    let server = TestServer::start().await?;
    let protected_file = server.file(FileSpec::random(55, 4096).filename("ext-sample.zip"));
    let target_url = protected_file.url().to_owned();
    let page_url = server.route("/protected", move |_req| {
        Reply::html(format!(
            "<title>Extension Target</title><a download href=\"{target_url}\">Download</a>"
        ))
    });

    let mut options =
        EngineOptions::new(temp.path().join("queue.db"), temp.path().join("downloads"));
    options.data_dir = Some(temp.path().to_path_buf());
    let engine = EngineHandle::start(options).await?;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;

    let control = app
        .api_control
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing api_control"))?
        .clone();
    let local_base = format!("http://127.0.0.1:{}", control.local_addr().port());
    let mut api_rx = control.subscribe();

    apply(&mut app, Message::Settings(true)).await;
    apply(&mut app, Message::SettingsPage(Page::Integrations)).await;
    let tall = Size::new(1120.0, 1600.0);

    let start_pair = click_in(&app, tall, "One-click pair extension")?;
    apply(&mut app, start_pair).await;
    assert!(app.pairing.window_active);
    let pin = app
        .pairing
        .pin
        .clone()
        .ok_or_else(|| anyhow::anyhow!("missing pairing PIN"))?;
    let active_text = format!(
        "Pairing window open ({}s remaining). PIN: {pin}",
        app.pairing.remaining_secs
    );
    assert!(simulator_at(&app, tall).find(active_text.as_str()).is_ok());

    // Cancel pairing button closes the window; then re-open for 1-click pairing.
    let cancel_pair = click_in(&app, tall, "Cancel pairing")?;
    apply(&mut app, cancel_pair).await;
    assert!(!app.pairing.window_active);

    let start_pair = click_in(&app, tall, "One-click pair extension")?;
    apply(&mut app, start_pair).await;
    assert!(app.pairing.window_active);

    let ext_origin = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let ext_client = reqwest::Client::new();

    // Active pairing window immediately pairs with one click and auto-closes.
    let instant_pair: ruscello_api::PairingResponse = ext_client
        .post(format!("{local_base}/api/v1/pair/request"))
        .header("Origin", ext_origin)
        .json(&serde_json::json!({ "client_name": "Chrome Quick Pair" }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(instant_pair.status, "paired");
    let ext_token_1 = instant_pair
        .token
        .ok_or_else(|| anyhow::anyhow!("missing instant pairing token"))?;

    let pairing_event = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Ok(ruscello_api::ApiEvent::PairingChanged(ov)) = api_rx.recv().await
                && ov.paired_count == 1
            {
                return Ok::<_, anyhow::Error>(ruscello_api::ApiEvent::PairingChanged(ov));
            }
        }
    })
    .await??;
    apply(&mut app, Message::Api(pairing_event)).await;
    assert_eq!(app.pairing.paired_count, 1);
    assert!(!app.pairing.window_active);

    // With pairing window closed, exercise pending request + explicit Approve flow.

    let pair_req: ruscello_api::PairingResponse = ext_client
        .post(format!("{local_base}/api/v1/pair/request"))
        .header("Origin", ext_origin)
        .json(&serde_json::json!({ "client_name": "Chrome MV3 Test" }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pair_req.status, "pending");
    let request_id = pair_req
        .request_id
        .ok_or_else(|| anyhow::anyhow!("missing request_id"))?;

    let pairing_event = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Ok(ruscello_api::ApiEvent::PairingChanged(ov)) = api_rx.recv().await
                && !ov.pending.is_empty()
            {
                return Ok::<_, anyhow::Error>(ruscello_api::ApiEvent::PairingChanged(ov));
            }
        }
    })
    .await??;
    apply(&mut app, Message::Api(pairing_event)).await;

    let pending_text = format!("Extension pairing request from Chrome MV3 Test ({ext_origin})");
    assert!(simulator_at(&app, tall).find(pending_text.as_str()).is_ok());
    let narrow = Size::new(950.0, 1600.0);
    assert!(
        matches!(click_in(&app, narrow, "Reject")?, Message::RejectPairing(ref id) if id == &request_id)
    );
    apply(&mut app, Message::Locale(Locale::Italian)).await;
    assert!(
        matches!(click_in(&app, narrow, "Rifiuta")?, Message::RejectPairing(ref id) if id == &request_id)
    );
    assert!(
        matches!(click_in(&app, narrow, "Approva")?, Message::ApprovePairing(ref id) if id == &request_id)
    );
    apply(&mut app, Message::Locale(Locale::English)).await;

    let approve = click_in(&app, tall, "Approve")?;
    apply(&mut app, approve).await;
    assert_eq!(app.pairing.paired_count, 2);

    let status_resp: ruscello_api::PairingResponse = ext_client
        .get(format!("{local_base}/api/v1/pair/status/{request_id}"))
        .header("Origin", ext_origin)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(status_resp.status, "paired");
    let ext_token = status_resp
        .token
        .ok_or_else(|| anyhow::anyhow!("missing issued extension token"))?;

    let analyze = ext_client
        .post(format!("{local_base}/api/v1/linkgrabber/analyze"))
        .header("Origin", ext_origin)
        .bearer_auth(&ext_token)
        .json(&serde_json::json!({
            "url": page_url,
            "cookies": ["session=abc123"],
            "user_agent": "ExtAgent/1.0",
            "referer": "https://referrer.test/",
            "open_in_ui": true
        }))
        .send()
        .await?;
    assert_eq!(analyze.status(), reqwest::StatusCode::OK);

    let analyze_event = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Ok(event @ ruscello_api::ApiEvent::AnalyzePage { .. }) = api_rx.recv().await {
                return Ok::<_, anyhow::Error>(event);
            }
        }
    })
    .await??;
    apply(&mut app, Message::Api(analyze_event)).await;
    assert!(app.add.is_some());
    apply(&mut app, Message::CloseAdd).await;

    apply(&mut app, Message::Settings(true)).await;
    apply(&mut app, Message::SettingsPage(Page::Integrations)).await;
    let revoke = click_in(&app, tall, "Revoke all paired extensions")?;
    apply(&mut app, revoke).await;
    assert_eq!(app.pairing.paired_count, 0);

    for token in [&ext_token_1, &ext_token] {
        let rejected = ext_client
            .get(format!("{local_base}/api/v1/queue"))
            .header("Origin", ext_origin)
            .bearer_auth(token)
            .send()
            .await?;
        assert_eq!(rejected.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    apply(&mut app, Message::Close).await;
    Ok(())
}

#[tokio::test]
async fn configures_automation_settings_and_switches_languages_cleanly() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let watch_dir = temp.path().join("watched");
    std::fs::create_dir_all(&watch_dir)?;

    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    let engine = EngineHandle::start(EngineOptions::new(
        temp.path().join("queue.db"),
        temp.path().join("downloads"),
    ))
    .await?;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;

    let spacious = Size::new(1120.0, 2400.0);
    apply(&mut app, Message::Settings(true)).await;
    let open_auto = click_in(&app, spacious, "Automation")?;
    apply(&mut app, open_auto).await;

    {
        let mut ui = simulator_at(&app, spacious);
        assert!(ui.find("Power & Queue Completion").is_ok());
        assert!(ui.find("Time-of-Day Scheduler").is_ok());
        assert!(ui.find("Checksums, Extraction & Hooks").is_ok());
        assert!(ui.find("Watch Folders (.torrent, .dlc, .txt)").is_ok());
    }

    let pick_sleep = click_in(&app, spacious, "Sleep")?;
    apply(&mut app, pick_sleep).await;
    apply(
        &mut app,
        Message::Automation(AutomationMsg::ToggleScheduleEnabled(true)),
    )
    .await;
    let add_schedule = click_in(&app, spacious, "Add schedule rule")?;
    apply(&mut app, add_schedule).await;

    apply(
        &mut app,
        Message::Automation(AutomationMsg::ToggleAutoExtract(true)),
    )
    .await;
    apply(
        &mut app,
        Message::Automation(AutomationMsg::ArchivePasswordInput("vault-pw".into())),
    )
    .await;
    let add_pw = click_in(&app, spacious, "Add password")?;
    apply(&mut app, add_pw).await;

    let add_watch = click_in(&app, spacious, "Add watch rule")?;
    apply(&mut app, add_watch).await;
    apply(
        &mut app,
        Message::Automation(AutomationMsg::WatchRuleDirChanged(
            0,
            watch_dir.display().to_string(),
        )),
    )
    .await;
    apply(
        &mut app,
        Message::Automation(AutomationMsg::ToggleWatchRuleTxt(0, true)),
    )
    .await;
    apply(
        &mut app,
        Message::Automation(AutomationMsg::WatchRuleBehaviorChanged(
            0,
            WatchProcessedBehavior::MoveToProcessed,
        )),
    )
    .await;

    let save = click_in(&app, spacious, "Save")?;
    apply(&mut app, save).await;

    let saved = engine.snapshot().await?.automation;
    assert_eq!(saved.completion_action, QueueCompletionAction::Sleep);
    assert!(saved.schedule.enabled);
    assert_eq!(saved.schedule.rules.len(), 1);
    assert!(saved.post_processing.auto_extract);
    assert_eq!(saved.post_processing.archive_passwords, vec!["vault-pw"]);
    assert_eq!(saved.watch_folders.rules.len(), 1);
    assert_eq!(saved.watch_folders.rules[0].directory, watch_dir);
    assert!(saved.watch_folders.rules[0].import_txt);

    let scan_now = click_in(&app, spacious, "Scan now")?;
    apply(&mut app, scan_now).await;
    assert!(
        simulator_at(&app, spacious)
            .find("Watch folder scan completed.")
            .is_ok()
    );

    // Switch to Italian and confirm Automation UI renders completely without raw English keys.
    let open_general = click_in(&app, spacious, "General")?;
    apply(&mut app, open_general).await;
    let to_italian = click_in(&app, spacious, "Italiano")?;
    apply(&mut app, to_italian).await;
    let open_auto_it = click_in(&app, spacious, "Automazione")?;
    apply(&mut app, open_auto_it).await;

    let mut ui_it = simulator_at(&app, spacious);
    assert!(ui_it.find("Energia e fine coda").is_ok());
    assert!(ui_it.find("Pianificatore orario").is_ok());
    assert!(ui_it.find("Checksum, estrazione archivi e comandi").is_ok());
    assert!(
        ui_it
            .find("Cartelle monitorate (.torrent, .dlc, .txt)")
            .is_ok()
    );
    assert!(ui_it.find("Power & Queue Completion").is_err());
    drop(ui_it);

    engine.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn displays_post_processing_stages_schedule_status_and_cancellable_countdown()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    let engine = EngineHandle::start(EngineOptions::new(
        temp.path().join("queue.db"),
        temp.path().join("downloads"),
    ))
    .await?;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;

    let id = DownloadId(901);
    let mut download = Download::new(
        id,
        Source::Http {
            url: "https://example.test/archive.7z".into(),
        },
        temp.path().to_owned(),
    );
    download.filename = Some("archive.7z".into());
    download.transition(Status::Downloading)?;
    download.transition(Status::PostProcessing)?;
    app.queue.order.push(id);
    app.queue.downloads.insert(id, download);
    app.queue.rebuild();

    for (stage, label) in [
        (PostProcessStage::VerifyingChecksum, "Verifying checksum"),
        (PostProcessStage::ExtractingArchive, "Extracting archive"),
        (PostProcessStage::RunningCommand, "Running hook"),
    ] {
        apply(
            &mut app,
            Message::Event(EngineEvent::PostProcessing { id, stage }),
        )
        .await;
        assert!(simulator(&app).find(label).is_ok());
    }

    apply(
        &mut app,
        Message::Event(EngineEvent::ScheduleChanged(ScheduleDecision {
            pause_queue: false,
            speed_limit_bytes_per_sec: Some(512 * 1024),
            active_rule_name: Some("Night".into()),
        })),
    )
    .await;
    assert!(simulator(&app).find("Schedule: 512.0 KiB/s").is_ok());

    apply(
        &mut app,
        Message::Event(EngineEvent::ScheduleChanged(ScheduleDecision {
            pause_queue: true,
            speed_limit_bytes_per_sec: None,
            active_rule_name: Some("Daytime".into()),
        })),
    )
    .await;
    assert!(simulator(&app).find("Schedule: Paused").is_ok());

    apply(
        &mut app,
        Message::Event(EngineEvent::CompletionCountdown {
            action: QueueCompletionAction::Sleep,
            remaining_secs: 25,
        }),
    )
    .await;
    assert_eq!(
        app.queue.completion_countdown,
        Some((QueueCompletionAction::Sleep, 25))
    );
    let expected_banner = app.strings.with(
        "completion-countdown-banner",
        [
            ("action", app.strings.get("completion-sleep")),
            ("seconds", "25".into()),
        ],
    );
    assert!(simulator(&app).find(expected_banner.as_str()).is_ok());

    let cancel = click(&app, "Cancel")?;
    apply(&mut app, cancel).await;
    assert!(app.queue.completion_countdown.is_none());
    assert!(simulator(&app).find(expected_banner.as_str()).is_err());

    engine.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn submits_ftp_url_through_add_dialog_and_masks_password() -> anyhow::Result<()> {
    let ftp = MockFtpServer::start(FtpServerOptions {
        credentials: Some(("alice".into(), "s3cr3t-ftp-pw".into())),
        allow_tls: false,
        require_tls: false,
        implicit_tls: false,
        drop_first_after_bytes: None,
        allow_restart: true,
        support_size: true,
    })
    .await;
    let payload: Vec<u8> = (0..(16 * 1024_usize))
        .map(|i| ((i * 29) % 251) as u8)
        .collect();
    ftp.register_file("/pub/gui-ftp.bin", payload.clone());

    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    let mut opts = EngineOptions::new(temp.path().join("queue.db"), temp.path().join("downloads"));
    opts.automation.post_processing.auto_verify_checksums = false;
    let engine = EngineHandle::start(opts).await?;
    let mut events = engine.subscribe();
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;

    let open_add = click(&app, "Add")?;
    apply(&mut app, open_add).await;
    let raw_url = format!(
        "ftp://alice:s3cr3t-ftp-pw@127.0.0.1:{}/pub/gui-ftp.bin",
        ftp.port()
    );
    let masked_url = format!("ftp://alice@127.0.0.1:{}/pub/gui-ftp.bin", ftp.port());
    let edit = app.update(Message::EditAdd(text_editor::Action::Edit(
        text_editor::Edit::Paste(std::sync::Arc::new(raw_url)),
    )));
    for message in task_messages(edit).await {
        apply(&mut app, message).await;
    }

    {
        let mut ui = simulator(&app);
        assert!(ui.find("FTP / FTPS link").is_ok());
        assert!(ui.find(masked_url.as_str()).is_ok());
    }

    let submit = click(&app, "Add")?;
    apply(&mut app, submit).await;

    let id = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Ok(EngineEvent::StatusChanged {
                id,
                status: Status::Completed,
            }) = events.recv().await
            {
                return Ok::<_, anyhow::Error>(id);
            }
        }
    })
    .await??;

    let snapshot = engine.snapshot().await?;
    assert_eq!(snapshot.downloads.len(), 1);
    assert_eq!(snapshot.downloads[0].id, id);
    assert!(matches!(
        &snapshot.downloads[0].source,
        Source::Ftp { url } if url == &masked_url && !url.contains("s3cr3t-ftp-pw")
    ));
    apply(&mut app, Message::Snapshot(Some(Box::new(snapshot)))).await;
    assert!(simulator(&app).find("gui-ftp.bin").is_ok());
    assert!(simulator(&app).find("s3cr3t-ftp-pw").is_err());
    assert_eq!(
        std::fs::read(temp.path().join("downloads/gui-ftp.bin"))?,
        payload
    );

    engine.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn update_banner_stages_verified_release_and_checkpoints_active_download()
-> anyhow::Result<()> {
    use std::time::Duration;

    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    let server = TestServer::start().await?;
    let fixture = server.file(
        FileSpec::random(88, 8 * 1024 * 1024)
            .filename("update-resume.bin")
            .throttle_per_conn(256 * 1024),
    );
    let options = EngineOptions::new(temp.path().join("queue.db"), temp.path().join("downloads"));
    let engine = EngineHandle::start(options.clone()).await?;
    let mut request = ruscello_engine::AddDownload::new(Source::Http {
        url: fixture.url().into(),
    });
    request.max_connections = Some(std::num::NonZeroUsize::MIN);
    let id = engine.add(request).await?;
    let snapshot = tokio::time::timeout(Duration::from_secs(12), async {
        let mut poll = tokio::time::interval(Duration::from_millis(50));
        loop {
            poll.tick().await;
            let snapshot = engine.snapshot().await?;
            if snapshot
                .downloads
                .iter()
                .any(|entry| entry.id == id && entry.downloaded_bytes > 0)
            {
                break Ok::<_, ruscello_engine::EngineError>(snapshot);
            }
        }
    })
    .await??;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(&mut app, Message::Snapshot(Some(Box::new(snapshot)))).await;
    let bytes = b"desktop update package fixture";
    let release = crate::updater::fixture_release(&server, bytes, bytes, "v1.1.0", "1.0.0")
        .await?
        .ok_or_else(|| anyhow::anyhow!("Fixture release was not discovered"))?;
    apply(
        &mut app,
        Message::UpdateChecked(crate::updater::UpdateStatus::Available(Box::new(release))),
    )
    .await;
    let banner = app
        .strings
        .with("update-available", [("version", "v1.1.0".to_owned())]);
    let message = click(&app, &banner)?;
    apply(&mut app, message).await;
    assert!(simulator(&app).find("Check now").is_ok());
    assert!(
        simulator(&app)
            .find("A release note from the local fixture.")
            .is_ok()
    );
    apply(&mut app, Message::Locale(Locale::Italian)).await;
    let message = click(&app, "Aggiorna e riavvia")?;
    let task = app.update(message);
    assert!(app.update_progress.is_some());
    let download_status = app.strings.with(
        "update-downloading",
        [
            ("downloaded", crate::view::size(&app.strings, 0)),
            ("total", crate::view::size(&app.strings, 0)),
        ],
    );
    assert!(simulator(&app).find(download_status.as_str()).is_ok());
    for message in task_messages(task).await {
        apply(&mut app, message).await;
    }

    assert!(
        app.restart
            .lock()
            .is_ok_and(|mut restart| restart.take().is_some())
    );
    assert!(engine.snapshot().await.is_err());
    let resumed = EngineHandle::start(options).await?;
    let snapshot = resumed.snapshot().await?;
    let recovered = snapshot
        .downloads
        .iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| anyhow::anyhow!("Missing checkpointed download"))?;
    assert!(recovered.downloaded_bytes > 0);
    assert!(recovered.downloaded_bytes < 8 * 1024 * 1024);
    resumed.shutdown().await?;
    Ok(())
}

#[test]
#[ignore = "generates documentation screenshots in a temporary directory"]
fn render_quickstart_screenshots() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    app.preferences.motion = false;
    let mut download = Download::new(
        DownloadId(1),
        Source::Http {
            url: "https://example.test/field-recordings.zip".into(),
        },
        temp.path().to_owned(),
    );
    download.filename = Some("field-recordings.zip".into());
    download.total_bytes = Some(240 * 1024 * 1024);
    download.transition(Status::Downloading)?;
    download.downloaded_bytes = 96 * 1024 * 1024;
    let id = download.id;
    let _ = app.update(Message::Snapshot(Some(Box::new(
        ruscello_engine::EngineSnapshot {
            downloads: vec![download],
            packages: Vec::new(),
            limits: Default::default(),
            temporary_bandwidth: None,
            recovery: ruscello_engine::DatabaseRecovery::Unchanged,
            categories: Default::default(),
            torrent: Default::default(),
            telemetry: Default::default(),
            sidecars: Default::default(),
            automation: Default::default(),
            completion_countdown: None,
            schedule: Default::default(),
        },
    ))));
    let _ = app.update(Message::Select(id));
    app.disk_space = Some(128 * 1024 * 1024 * 1024);
    let theme = Theme::Light;
    let output = std::env::var_os("RUSCELLO_SCREENSHOT_DIR")
        .map_or_else(|| temp.path().to_owned(), std::path::PathBuf::from);
    simulator(&app)
        .snapshot(&theme)?
        .matches_image(output.join("queue.png"))?;
    let _ = app.update(Message::SettingsPage(Page::About));
    simulator(&app)
        .snapshot(&theme)?
        .matches_image(output.join("about.png"))?;
    Ok(())
}

#[tokio::test]
async fn prevents_long_filename_and_simultaneous_speed_overlap_in_queue_rows() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    app.preferences.motion = false;
    apply(&mut app, Message::Locale(Locale::Italian)).await;

    let id = DownloadId(77);
    let long_name = "cachyos-desktop-linux-260809.iso";
    let mut torrent = Download::new(
        id,
        Source::Torrent(TorrentSource::Magnet(
            "magnet:?xt=urn:btih:ca3dfd05c8d0012216581ded3a9c916c8a47c94e&dn=cachyos-desktop-linux-260809.iso&xl=3188850688&tr=udp%3A%2F%2Ffosstorrents.com%3A6969%2Fannounce".into(),
        )),
        temp.path().to_owned(),
    );
    torrent.filename = Some(long_name.into());
    torrent.total_bytes = Some(3_188_850_688);
    torrent.transition(Status::Downloading)?;
    torrent.downloaded_bytes = 286_996_562;
    app.queue.order.push(id);
    app.queue.downloads.insert(id, torrent);
    app.queue.rebuild();

    apply(
        &mut app,
        Message::Event(EngineEvent::TorrentProgress(vec![TorrentRuntimeProgress {
            checking_existing_pieces: false,
            id,
            download_rate_bps: 26_424_115,
            upload_rate_bps: 1_258_291,
            uploaded_bytes: 4_194_304,
            seed_ratio: 0.02,
            seed_elapsed_secs: 10,
            peers_connected: 12,
            peers_total: 24,
            seeders_connected: 9,
            eta_secs: Some(120),
            piece_count: 100,
        }])),
    )
    .await;
    apply(&mut app, Message::Select(id)).await;

    for viewport in [Size::new(950.0, 490.0), Size::new(1120.0, 720.0)] {
        apply(&mut app, Message::Resize(viewport)).await;
        let mut ui = simulator_at(&app, viewport);
        let bounds = |ui: &mut Simulator<'_, Message, Theme, iced::Renderer>, label: &str| {
            let element = ui.find(label)?;
            let visible = element
                .visible_bounds()
                .ok_or_else(|| anyhow::anyhow!("{label} hidden"))?;
            Ok::<_, anyhow::Error>((element.bounds(), visible))
        };
        let (_, name) = bounds(&mut ui, long_name)?;
        let (_, size) = bounds(&mut ui, "3.0 GiB")?;
        let (download_layout, download) = bounds(&mut ui, "25.2 MiB/s")?;
        let (upload_layout, upload) = bounds(&mut ui, "1.2 MiB/s")?;
        assert!(name.x + name.width <= size.x);
        assert!((download.width - download_layout.width).abs() <= 1.0);
        assert!((upload.width - upload_layout.width).abs() <= 1.0);
        assert!(download.x + download.width <= upload.x);
        let (_, download_header) = bounds(&mut ui, "Velocità download")?;
        let (_, upload_header) = bounds(&mut ui, "Velocità upload")?;
        assert!((download.x - download_header.x).abs() <= 1.0);
        assert!((upload.x - upload_header.x).abs() <= 1.0);
    }
    Ok(())
}

#[test]
fn speed_settings_slider_and_kib_input_keep_engine_units() -> anyhow::Result<()> {
    use crate::settings::Number;

    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    let _ = app.update(Message::Settings(true));
    let _ = app.update(Message::SettingsPage(Page::Speed));
    let _ = app.update(Message::SettingNumber(
        Number::Bandwidth,
        "256000".to_owned(),
    ));

    let is_bandwidth = |message: Message, expected: &str| matches!(message, Message::SettingNumber(Number::Bandwidth, value) if value == expected);
    let mut ui = simulator(&app);
    ui.click("250")?;
    ui.tap_key(iced::keyboard::key::Named::End);
    ui.typewrite("1");
    assert!(
        ui.into_messages()
            .any(|message| is_bandwidth(message, "2561024"))
    );

    let mut ui = simulator(&app);
    let label = ui.find(app.strings.get(Number::Bandwidth.key()))?.bounds();
    let field = ui.find("250")?.bounds();
    ui.point_at(Point::new(label.x + 100.0, field.center().y));
    ui.simulate([iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
        iced::mouse::Button::Left,
    ))]);
    let endpoint = Point::new(label.x - 30.0, field.center().y);
    ui.point_at(endpoint);
    ui.simulate([
        iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: endpoint }),
        iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
            iced::mouse::Button::Left,
        )),
    ]);
    assert!(ui.into_messages().any(|message| is_bandwidth(message, "")));
    Ok(())
}

#[tokio::test]
async fn package_open_state_survives_restarting_the_app() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    let populate = |app: &mut App| {
        for index in 1..=3 {
            let id = DownloadId(index);
            let package = PackageId(index);
            let mut download = Download::new(
                id,
                Source::Http {
                    url: format!("https://example.test/{index}.bin"),
                },
                temp.path().to_owned(),
            );
            download.package = Some(package);
            app.queue
                .packages
                .insert(package, format!("Package {index}"));
            app.queue.order.push(id);
            app.queue.downloads.insert(id, download);
        }
        app.queue.rebuild();
    };
    populate(&mut app);
    apply(&mut app, Message::Package(PackageId(1))).await;
    apply(&mut app, Message::Package(PackageId(2))).await;
    apply(&mut app, Message::Package(PackageId(1))).await;
    drop(app);

    let preferences = Preferences::load(&temp.path().join("gui.json"))?;
    let mut restored = app_with_preferences(&temp, preferences)?;
    populate(&mut restored);
    use crate::queue::ListRow::Download as Row;
    assert!(restored.queue.rows.contains(&Row(DownloadId(1))));
    assert!(!restored.queue.rows.contains(&Row(DownloadId(2))));
    assert!(restored.queue.rows.contains(&Row(DownloadId(3))));
    Ok(())
}

#[test]
fn opening_and_dismissing_the_row_menu_keeps_the_rendered_queue_scroll() -> anyhow::Result<()> {
    use iced_test::core::{
        Rectangle, Vector,
        renderer::Headless,
        widget::{
            Id, Operation,
            operation::scrollable::{AbsoluteOffset, Scrollable, scroll_to},
        },
    };
    use iced_test::runtime::{UserInterface, user_interface::Cache};

    struct QueueOffset(Option<Vector>);
    impl Operation for QueueOffset {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn scrollable(
            &mut self,
            id: Option<&Id>,
            _bounds: Rectangle,
            _content: Rectangle,
            translation: Vector,
            _state: &mut dyn Scrollable,
        ) {
            if id == Some(&crate::view::queue_id()) {
                self.0 = Some(translation);
            }
        }
    }

    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    let viewport = Size::new(1000.0, 550.0);
    let _ = app.update(Message::Resize(viewport));
    for index in 1..=70 {
        let id = DownloadId(index);
        let download = Download::new(
            id,
            Source::Torrent(TorrentSource::File(
                temp.path().join(format!("{index}.torrent")),
            )),
            temp.path().to_owned(),
        );
        app.queue.order.push(id);
        app.queue.downloads.insert(id, download);
    }
    app.queue.rebuild();
    let _ = app.update(Message::Scrolled {
        offset: 2_100.0,
        height: 350.0,
    });
    let mut renderer = iced_test::futures::futures::executor::block_on(iced::Renderer::new(
        iced::Font::DEFAULT,
        iced::Pixels(14.0),
        Some("tiny-skia"),
    ))
    .ok_or_else(|| anyhow::anyhow!("software renderer unavailable"))?;
    let window = window::Id::unique();
    let mut ui = UserInterface::build(app.view(window), viewport, Cache::default(), &mut renderer);
    ui.operate(
        &renderer,
        &mut scroll_to(
            crate::view::queue_id(),
            AbsoluteOffset {
                x: None,
                y: Some(2_100.0),
            },
        ),
    );
    let mut cache = ui.into_cache();
    for action in [
        None,
        Some(Message::Menu(DownloadId(70))),
        Some(Message::CloseMenu),
    ] {
        if let Some(message) = action {
            let _ = app.update(message);
        }
        let mut ui = UserInterface::build(app.view(window), viewport, cache, &mut renderer);
        let mut offset = QueueOffset(None);
        ui.operate(&renderer, &mut offset);
        assert!(
            offset.0.is_some_and(|offset| offset.y > 1_800.0),
            "{:?}",
            offset.0
        );
        cache = ui.into_cache();
    }
    Ok(())
}

#[tokio::test]
async fn queue_header_drag_persists_and_context_menu_opens_at_the_pointer() -> anyhow::Result<()> {
    use crate::app::{Column, Divider};

    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    app.preferences.motion = false;
    let id = DownloadId(12);
    let mut download = Download::new(
        id,
        Source::Http {
            url: "https://example.test/menu.bin".to_owned(),
        },
        temp.path().to_owned(),
    );
    download.filename = Some("menu.bin".to_owned());
    app.queue.order.push(id);
    app.queue.downloads.insert(id, download);
    app.queue.rebuild();
    let viewport = Size::new(1120.0, 720.0);

    let right_click = |ui: &mut Simulator<'_, Message, Theme, iced::Renderer>, point| {
        ui.point_at(point);
        ui.simulate([iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
            iced::mouse::Button::Right,
        ))]);
    };
    let (point, messages) = {
        let mut ui = simulator(&app);
        let point = ui.find("menu.bin")?.bounds().center();
        right_click(&mut ui, point);
        (point, ui.into_messages().collect::<Vec<_>>())
    };
    apply(&mut app, Message::PointerMoved(point)).await;
    for message in messages {
        apply(&mut app, message).await;
    }
    assert_eq!(app.menu, Some(point));
    {
        let mut ui = simulator(&app);
        let first = ui.find(app.strings.get("pause"))?.bounds();
        assert!((first.y - point.y).abs() < 28.0);
        assert!((first.x - point.x).abs() < 28.0);
        ui.point_at(Point::new(10.0, viewport.height - 10.0));
        ui.simulate([iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
            iced::mouse::Button::Left,
        ))]);
        assert!(ui.into_messages().any(|m| matches!(m, Message::CloseMenu)));
    }
    apply(&mut app, Message::CloseMenu).await;

    let column = Column::Upload;
    let divider = Divider::Column(column);
    let original = crate::view::column_width(&app, column);
    let (grip, messages) = {
        let mut ui = simulator(&app);
        let header = ui.find(app.strings.get(column.key()))?.bounds();
        let grip = Point::new(header.x + original - 3.0, header.center().y);
        ui.point_at(grip);
        ui.simulate([iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
            iced::mouse::Button::Left,
        ))]);
        (grip, ui.into_messages().collect::<Vec<_>>())
    };
    assert!(
        messages
            .iter()
            .any(|m| matches!(m, Message::StartResize(d) if *d == divider))
    );
    apply(&mut app, Message::PointerMoved(grip)).await;
    for message in messages {
        apply(&mut app, message).await;
    }
    apply(
        &mut app,
        Message::PointerMoved(Point::new(grip.x + 55.0, grip.y)),
    )
    .await;
    apply(&mut app, Message::EndResize).await;
    let saved = Preferences::load(&temp.path().join("gui.json"))?;
    assert_eq!(saved.column_widths[column as usize], Some(original + 55.0));
    Ok(())
}

#[tokio::test]
async fn stops_download_without_removing_it_and_exposes_seeding_stop_controls() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    app.preferences.check_updates = false;
    app.preferences.motion = false;

    let server = TestServer::start().await?;
    let file = server.file(
        FileSpec::random(21, 512 * 1024)
            .filename("stoppable.bin")
            .throttle_per_conn(64 * 1024),
    );
    let engine = EngineHandle::start(EngineOptions::new(
        temp.path().join("queue.db"),
        temp.path().join("downloads"),
    ))
    .await?;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;

    let mut req = ruscello_engine::AddDownload::new(Source::Http {
        url: file.url().into(),
    });
    req.start_immediately = false;
    let id = engine.add(req).await?;
    apply(
        &mut app,
        Message::Snapshot(Some(Box::new(engine.snapshot().await?))),
    )
    .await;
    apply(&mut app, Message::Select(id)).await;
    apply(
        &mut app,
        Message::SingleAction(id, crate::actions::Action::Stop),
    )
    .await;

    let snapshot = engine.snapshot().await?;
    assert_eq!(snapshot.downloads.len(), 1);
    assert_eq!(snapshot.downloads[0].status(), Status::Stopped);
    apply(&mut app, Message::Snapshot(Some(Box::new(snapshot)))).await;

    assert!(simulator(&app).find("Stopped").is_ok());
    let _ = app.update(Message::Status(crate::queue::StatusFilter::Stopped));
    assert!(simulator(&app).find("stoppable.bin").is_ok());
    let _ = app.update(Message::Status(crate::queue::StatusFilter::All));
    let _ = app.update(Message::Menu(id));
    assert!(simulator(&app).find("Resume").is_ok());
    assert!(simulator(&app).find("Stop").is_err());

    engine.shutdown().await?;

    // Verify seeding torrent Stop / Resume seeding labels in context menu.
    let torrent_id = DownloadId(88);
    let mut seeding = Download::new(
        torrent_id,
        Source::Torrent(TorrentSource::Magnet(
            "magnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=SeededISO".into(),
        )),
        temp.path().to_owned(),
    );
    seeding.filename = Some("SeededISO".into());
    seeding.transition(Status::Resolving)?;
    seeding.transition(Status::Downloading)?;
    seeding.transition(Status::Seeding)?;
    app.queue.order.push(torrent_id);
    app.queue.downloads.insert(torrent_id, seeding);
    app.queue.rebuild();

    let _ = app.update(Message::Select(torrent_id));
    let _ = app.update(Message::Menu(torrent_id));
    assert!(simulator(&app).find("Stop seeding").is_ok());
    if let Some(entry) = app.queue.downloads.get_mut(&torrent_id) {
        entry.transition(Status::Completed)?;
    }
    app.queue.rebuild();
    let _ = app.update(Message::Select(torrent_id));
    let _ = app.update(Message::Menu(torrent_id));
    assert!(simulator(&app).find("Resume seeding").is_ok());
    Ok(())
}

#[tokio::test]
async fn italian_labels_fit_without_clipping_and_panes_resize_and_persist() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    app.preferences.motion = false;
    apply(&mut app, Message::Locale(Locale::Italian)).await;

    let id = DownloadId(1);
    let mut download = Download::new(
        id,
        Source::Http {
            url: "https://example.test/fixture.zip".into(),
        },
        temp.path().to_owned(),
    );
    download.filename = Some("fixture.zip".into());
    download.transition(ruscello_core::Status::Downloading)?;
    app.queue.order.push(id);
    app.queue.downloads.insert(id, download);
    app.queue.rebuild();

    let viewport = Size::new(1200.0, 680.0);
    apply(&mut app, Message::Resize(viewport)).await;
    {
        let mut ui = simulator_at(&app, viewport);
        let check_unclipped = |ui: &mut iced_test::Simulator<'_, Message>, label: &str| {
            let element = ui
                .find(label)
                .map_err(|err| anyhow::anyhow!("missing {label}: {err}"))?;
            let full = element.bounds();
            let visible = element
                .visible_bounds()
                .ok_or_else(|| anyhow::anyhow!("missing visible bounds for {label}"))?;
            assert!(
                visible.width + 0.5 >= full.width,
                "{label} clipped: visible={visible:?}, full={full:?}"
            );
            Ok::<_, anyhow::Error>(visible)
        };
        let seeding = check_unclipped(&mut ui, "In condivisione")?;
        assert!(
            seeding.width >= 85.0,
            "unexpected seeding width: {seeding:?}"
        );
        let dim = check_unclipped(&mut ui, "Dimensione")?;
        let adv = check_unclipped(&mut ui, "Avanzamento")?;
        let speed = check_unclipped(&mut ui, "Velocità download")?;
        let eta = check_unclipped(&mut ui, "Tempo stimato")?;
        let active_status = check_unclipped(&mut ui, "Download in corso")?;
        assert!(active_status.width >= 95.0);
        assert!(dim.x + dim.width <= adv.x);
        assert!(adv.x + adv.width <= speed.x);
        assert!(speed.x + speed.width <= eta.x);
        assert!(eta.x + eta.width <= viewport.width - 85.0);
    }

    let initial_sidebar = app.sidebar_width();
    let initial_details = app.expanded_details_height();

    apply(
        &mut app,
        Message::PointerMoved(iced::Point::new(208.0, 300.0)),
    )
    .await;
    apply(&mut app, Message::StartResize(crate::app::Divider::Sidebar)).await;
    apply(
        &mut app,
        Message::PointerMoved(iced::Point::new(274.0, 300.0)),
    )
    .await;
    apply(&mut app, Message::EndResize).await;
    assert!(app.sidebar_width() > initial_sidebar + 50.0);

    apply(
        &mut app,
        Message::PointerMoved(iced::Point::new(500.0, 480.0)),
    )
    .await;
    apply(&mut app, Message::StartResize(crate::app::Divider::Details)).await;
    apply(
        &mut app,
        Message::PointerMoved(iced::Point::new(500.0, 420.0)),
    )
    .await;
    apply(&mut app, Message::EndResize).await;
    assert!(app.expanded_details_height() > initial_details + 50.0);

    let persisted = crate::preferences::Preferences::load(&temp.path().join("gui.json"))?;
    assert_eq!(persisted.sidebar_width, Some(app.sidebar_width()));
    assert_eq!(
        persisted.details_height,
        Some(app.expanded_details_height())
    );

    apply(
        &mut app,
        Message::ResetDivider(crate::app::Divider::Sidebar),
    )
    .await;
    assert_eq!(app.sidebar_width(), initial_sidebar);
    Ok(())
}

#[tokio::test]
async fn text_context_menu_supports_right_click_paste_select_all_and_clear() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    app.preferences.motion = false;

    apply(&mut app, Message::OpenAdd).await;
    assert!(simulator(&app).find(app.strings.get("paste")).is_ok());

    apply(
        &mut app,
        Message::TextMenuPaste(
            TextTarget::AddEditor,
            Some("https://example.test/one.zip".into()),
        ),
    )
    .await;
    assert_eq!(app.editor.text().trim(), "https://example.test/one.zip");

    apply(&mut app, Message::PointerMoved(Point::new(320.0, 220.0))).await;
    apply(&mut app, Message::OpenTextMenu(TextTarget::AddEditor)).await;
    assert!(app.text_menu.is_some());
    {
        let mut ui = simulator(&app);
        for key in ["cut", "copy", "paste", "select-all-text", "clear-text"] {
            assert!(
                ui.find(app.strings.get(key)).is_ok(),
                "missing text menu item {key}"
            );
        }
    }

    apply(&mut app, Message::RunTextMenu(TextMenuAction::SelectAll)).await;
    assert!(app.text_menu.is_none());
    assert_eq!(
        app.editor.selection().as_deref().map(str::trim),
        Some("https://example.test/one.zip")
    );

    apply(&mut app, Message::OpenTextMenu(TextTarget::AddEditor)).await;
    apply(&mut app, Message::RunTextMenu(TextMenuAction::Clear)).await;
    assert!(app.editor.text().trim().is_empty());
    assert!(
        app.add
            .as_ref()
            .is_some_and(|dialog| dialog.text.is_empty())
    );

    apply(&mut app, Message::CloseAdd).await;

    apply(
        &mut app,
        Message::TextMenuPaste(TextTarget::Search, Some("cachyos".into())),
    )
    .await;
    assert_eq!(app.queue.search, "cachyos");

    apply(&mut app, Message::OpenTextMenu(TextTarget::Search)).await;
    apply(&mut app, Message::RunTextMenu(TextMenuAction::Clear)).await;
    assert!(app.queue.search.is_empty());
    Ok(())
}

#[tokio::test]
async fn mouse_checkboxes_and_drag_select_multiple_downloads_across_packages() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let mut app = app(&temp)?;
    app.booting = false;
    app.preferences.motion = false;

    for (raw_id, pkg_id, name) in [
        (1, 1, "pkg1-a.bin"),
        (2, 1, "pkg1-b.bin"),
        (3, 2, "pkg2-a.bin"),
        (4, 2, "pkg2-b.bin"),
    ] {
        let id = DownloadId(raw_id);
        let mut download = Download::new(
            id,
            Source::Http {
                url: format!("https://example.test/{name}"),
            },
            temp.path().to_owned(),
        );
        download.package = Some(PackageId(pkg_id));
        download.filename = Some(name.into());
        app.queue.order.push(id);
        app.queue.downloads.insert(id, download);
        app.queue
            .packages
            .insert(PackageId(pkg_id), format!("Package {pkg_id}"));
    }
    app.queue.rebuild();

    apply(&mut app, Message::ToggleSelect(DownloadId(1))).await;
    apply(&mut app, Message::ToggleSelect(DownloadId(3))).await;
    assert_eq!(
        app.selection.iter().copied().collect::<Vec<_>>(),
        vec![DownloadId(1), DownloadId(3)]
    );
    {
        let mut ui = simulator(&app);
        assert!(
            ui.find(app.strings.with("selected-count", [("count", "2".into())]),)
                .is_ok()
        );
        assert!(ui.find(app.strings.get("deselect")).is_ok());
    }

    apply(&mut app, Message::ToggleSelectAll).await;
    assert_eq!(app.selection.len(), 4);
    apply(&mut app, Message::ToggleSelectAll).await;
    assert!(app.selection.is_empty());

    apply(&mut app, Message::PointerMoved(Point::new(340.0, 180.0))).await;
    apply(&mut app, Message::RowPress(DownloadId(1))).await;
    apply(
        &mut app,
        Message::PointerMoved(Point::new(340.0, 180.0 + crate::queue::ROW_HEIGHT * 3.0)),
    )
    .await;
    apply(&mut app, Message::EndResize).await;
    assert_eq!(
        app.selection.iter().copied().collect::<Vec<_>>(),
        vec![DownloadId(1), DownloadId(2), DownloadId(3)]
    );
    Ok(())
}

#[tokio::test]
async fn season_dialog_selects_episodes_and_builds_independent_hls_requests() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let server = TestServer::start().await?;
    let payload = serde_json::json!({
        "props": {
            "title": { "name": "GUI Show" },
            "loadedSeason": {
                "number": 2,
                "episodes": [
                    { "id": 501, "number": 1, "name": "Pilot", "duration": 10 },
                    { "id": 502, "number": 2, "name": "Second", "duration": 11 }
                ]
            }
        }
    });
    let mut escaped = String::new();
    for ch in payload.to_string().chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    let body = format!("<html><body><div data-page=\"{escaped}\"></div></body></html>");
    let season = server.route("/it/titles/123-gui-show/season-2/", move |_| {
        Reply::html(body.clone())
    });
    let engine = EngineHandle::start(EngineOptions::new(
        temp.path().join("queue.db"),
        temp.path().join("downloads"),
    ))
    .await?;
    let mut app = app(&temp)?;
    app.preferences.check_updates = false;
    apply(&mut app, Message::Started(Some(engine.clone()))).await;
    apply(&mut app, Message::Incoming(vec![season.clone()])).await;
    let url = ruscello_engine::Url::parse(&season)?;

    {
        let dialog = app
            .add
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing Add dialog"))?;
        assert!(matches!(
            dialog.previews.get(&url),
            Some(crate::add::Probe::Season(_))
        ));
        assert!(dialog.can_submit());
        let groups = dialog.requests("Batch".to_owned());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0.as_deref(), Some("GUI Show"));
        let requests = &groups[0].1;
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| matches!(&request.source, Source::Hoster { .. }))
        );
        assert_eq!(
            requests
                .iter()
                .map(|request| request.filename_hint.as_deref())
                .collect::<Vec<_>>(),
            vec![
                Some("GUI Show S02E01 Pilot"),
                Some("GUI Show S02E02 Second")
            ]
        );
        assert!(requests.iter().all(|request| {
            request.output_filename == request.filename_hint
                && request.media.as_ref().is_some_and(|media| {
                    media.kind == ruscello_engine::MediaKind::Hls
                        && media.format_selector.as_deref() == Some("best")
                })
        }));
    }
    assert!(simulator(&app).find("Select none").is_ok());

    let none = click(&app, "Select none")?;
    apply(&mut app, none).await;
    {
        let dialog = app
            .add
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing dialog"))?;
        assert!(!dialog.can_submit());
        assert!(dialog.requests("Batch".to_owned()).is_empty());
    }
    let all = click(&app, "Select all")?;
    apply(&mut app, all).await;
    apply(
        &mut app,
        Message::ToggleSeasonEpisode(url.clone(), "502".to_owned()),
    )
    .await;
    {
        let dialog = app
            .add
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing dialog"))?;
        assert!(dialog.can_submit());
        let groups = dialog.requests("Batch".to_owned());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].1.len(), 1);
        assert_eq!(
            groups[0].1[0].filename_hint.as_deref(),
            Some("GUI Show S02E01 Pilot")
        );
    }

    apply(&mut app, Message::Locale(Locale::Italian)).await;
    assert!(simulator(&app).find("Episodi della stagione").is_ok());
    engine.shutdown().await?;
    Ok(())
}
