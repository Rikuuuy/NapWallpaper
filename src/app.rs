//! UI-thread controller: startup order, one wallpaper window per monitor, the tray menu and
//! settings, Explorer restarts and display changes, exit sequence.

use std::path::{Path, PathBuf};

use crate::args::parse_args;
use crate::autostart::{self, REAL_KEYS};
use crate::config::{Config, config_path, load_from, save_to};
use crate::diag;
use crate::layout::{LayoutAction, MonitorChange, layout_action, monitor_changes};
use crate::media::{MediaError, display_name, heavy_video_message, media_kind};
use crate::menu::MenuCommand;
use crate::occlusion::{coverage, is_fullscreen, notification_state_is_fullscreen};
use crate::pause::{AutoReason, PauseState, PauseToggles, status_text};
use crate::platform::com::ComGuard;
use crate::platform::desktop::{AttachError, Host, HostWatch, find_host, host_is_valid, repaint_desktop, watch_host};
use crate::platform::dialog::{pick_media_file, show_error};
use crate::platform::monitor::{MonitorInfo, all_monitors};
use crate::platform::process::{
    install_console_handler, install_crash_handlers, set_dpi_awareness, signal_cleanup_done, single_instance,
};
use crate::platform::registry::exe_path;
use crate::platform::tray::{Tray, TrayMenuState};
use crate::platform::watch::{self, Watchers};
use crate::platform::window::{Ui, UiEvent, WallpaperWindow, WindowHandle, arm_watchdog, cancel_watchdog};
use crate::render::{RenderCmd, RenderEvent, RenderHandle, SurfaceId};
use crate::startup::{StartupFile, resolve_startup_file};
use crate::watchdog::{self, Check};

/// One monitor, the wallpaper window that covers it, and its render surface.
struct Wall {
    id: SurfaceId,
    monitor: MonitorInfo,
    window: WallpaperWindow,
    /// False while the monitor is fully covered; mirrors the render surface's flag.
    drawing: bool,
    /// The window is showing a real frame.
    shown: bool,
}

impl Wall {
    /// Destroys the window unless someone else (Explorer) already did.
    fn destroy(self) {
        if self.window.handle().is_alive() {
            self.window.destroy();
        }
    }
}

/// Everything the UI thread owns while the message loop runs.
struct App {
    /// The controller window: owner of dialogs and the tray menu.
    ui: WindowHandle,
    tray: Option<Tray>,
    /// Session, power and window-event registrations; `None` if installing them failed.
    watchers: Option<Watchers>,
    config: Config,
    /// Where `config` is saved; `None` when `APPDATA` is not set.
    config_path: Option<PathBuf>,
    pause: PauseState,
    /// The last session-lock and power-source states, for the `reevaluate:` log line.
    locked: bool,
    on_battery: bool,
    /// Whether `Play` (rather than `Pause`) was the last command sent; the render thread starts paused.
    playing: bool,
    /// The file the render thread plays, once it reported `Loaded`.
    current: Option<PathBuf>,
    /// The last file picked from the tray; only it gets the heavy-video warning, not the
    /// file restored at startup.
    chosen: Option<PathBuf>,
    render: Option<RenderHandle>,
    host: Option<Host>,
    /// Wakes a layout check when Explorer adds or reorders windows under the host.
    watch: Option<HostWatch>,
    walls: Vec<Wall>,
    /// Ids come from this counter and are never reused.
    next_id: u32,
    /// The file last sent with `Load`; the watchdog reloads it.
    wanted: Option<PathBuf>,
    /// Watchdog retries since the last check that found every monitor showing a frame.
    retries: u32,
    /// Set when the watchdog gave up; shown in the tooltip.
    failure: Option<&'static str>,
}

pub fn run() -> i32 {
    let Some(_instance) = single_instance() else { return 0 };
    crate::log!("NapWallpaper {} starting, args {:?}", env!("CARGO_PKG_VERSION"), std::env::args().skip(1).collect::<Vec<_>>());
    set_dpi_awareness();
    install_crash_handlers();
    let _com = match ComGuard::init_sta() {
        Ok(g) => g,
        Err(e) => {
            crate::log!("COM init failed: {e}");
            return 1;
        }
    };
    let mut args = parse_args(std::env::args_os());
    // Absolute, so the saved `last_file` still works when started from another directory.
    args.file = args.file.map(|f| std::path::absolute(&f).unwrap_or(f));
    let ui = match Ui::create() {
        Ok(ui) => ui,
        Err(e) => {
            crate::log!("controller window failed: {e}");
            return 1;
        }
    };
    install_console_handler(ui.handle());
    // Clears a stale frame left by a hard-killed earlier run.
    repaint_desktop();
    let config_path = config_path();
    let config = config_path.as_deref().map(load_from).unwrap_or_default();
    let render = match RenderHandle::spawn(ui.handle()) {
        Ok(r) => r,
        Err(e) => {
            crate::log!("render thread failed: {e}");
            return 1;
        }
    };
    let pause = PauseState::new(toggles(&config));
    // Without Explorer there is no tray yet; `TaskbarCreated` adds it later.
    let tray = Tray::add(ui.handle(), &status_text(&pause, None)).map_err(|e| diag!("tray icon failed: {e}")).ok();
    let watchers = watch::install(ui.handle()).map_err(|e| diag!("auto-pause watchers failed: {e}")).ok();
    let mut app = App {
        ui: ui.handle(),
        tray,
        watchers,
        config,
        config_path,
        pause,
        locked: false,
        on_battery: false,
        playing: false,
        current: None,
        chosen: None,
        render: Some(render),
        host: None,
        watch: None,
        walls: Vec::new(),
        next_id: 0,
        wanted: None,
        retries: 0,
        failure: None,
    };
    // The exe may have been moved or replaced since Start with Windows was turned on.
    if let Err(e) = exe_path().and_then(|exe| autostart::repair(&REAL_KEYS, &exe)) {
        show_error(app.ui, &format!("Could not update Start with Windows: {e}"));
    }
    if let Err(e) = app.reattach() {
        show_error(app.ui, &e.to_string());
    }
    app.send(RenderCmd::SetFit(app.config.fit_mode));
    app.send(RenderCmd::SetFpsCap(app.config.fps_cap));
    if args.test_pattern {
        app.send(RenderCmd::TestPattern);
    } else {
        match resolve_startup_file(args.file.as_deref(), &app.config, Path::exists) {
            StartupFile::Play(p) => app.load(p),
            // `last_file` stays in the config: the drive may come back.
            StartupFile::Missing(path) => {
                crate::log!("startup file missing: {}", path.display());
                show_error(app.ui, &MediaError::NotFound { path }.to_string())
            }
            StartupFile::Idle => {}
        }
    }
    // The first power notification arrives in the message loop; this is the state until then.
    app.set_on_battery(watch::on_battery());
    app.reevaluate();
    app.cache_menu_state();
    let result = ui.run(|event| match event {
        UiEvent::Render => app.on_render(),
        UiEvent::TaskbarCreated => app.on_taskbar_created(),
        UiEvent::WallpaperDestroyed => app.on_wallpaper_destroyed(),
        UiEvent::LayoutChanged => app.on_layout_changed(),
        UiEvent::TrayCommand(cmd) => app.on_tray_command(cmd),
        UiEvent::Close | UiEvent::EndSession => app.exit(),
        UiEvent::Reevaluate => {
            if let Some(w) = &mut app.watchers {
                w.track_foreground();
            }
            app.reevaluate();
        }
        UiEvent::SessionLock(locked) => app.on_session_lock(locked),
        UiEvent::PowerSource { on_battery } => {
            app.set_on_battery(on_battery);
            app.apply_pause();
        }
        // A lost device is caught at the next present.
        UiEvent::Resumed => app.on_layout_changed(),
        UiEvent::Watchdog => app.on_watchdog(),
    });
    if let Err(e) = result {
        diag!("message loop failed: {e}");
    }
    signal_cleanup_done();
    0
}

impl App {
    fn send(&self, cmd: RenderCmd) {
        if let Some(r) = &self.render {
            r.send(cmd);
        }
    }

    /// Writes the config; a failure is only logged, so the user never gets a dialog for it.
    fn save(&self) {
        let Some(p) = &self.config_path else { return };
        if let Err(e) = save_to(p, &self.config) {
            diag!("saving config to {} failed: {e}", p.display());
        }
    }

    /// Sends `Play` or `Pause` when the pause state flipped, and updates the tooltip.
    fn apply_pause(&mut self) {
        let play = self.pause.should_play();
        if play != self.playing {
            self.playing = play;
            self.send(if play { RenderCmd::Play } else { RenderCmd::Pause });
            crate::log!("{} ({:?})", if play { "play" } else { "pause" }, self.pause.reason());
        }
        if let Some(tray) = &self.tray {
            let name = self.current.as_deref().map(display_name);
            let text = match self.failure {
                Some(f) => format!("NapWallpaper - {f}"),
                None => status_text(&self.pause, name.as_deref()),
            };
            tray.set_tooltip(&text);
        }
    }

    /// Recomputes fullscreen and per-monitor coverage. A covered monitor stops drawing while
    /// the others keep playing; playback pauses only when every monitor is covered or another
    /// condition holds. Fullscreen on any monitor pauses all of them.
    fn reevaluate(&mut self) {
        watch::clear_pending();
        let fullscreen = self.config.pause_on_fullscreen
            && (notification_state_is_fullscreen(watch::notification_state())
                || watch::foreground().is_some_and(|(w, m)| is_fullscreen(&w, m)));
        let (per_monitor, all_covered) = if self.config.pause_when_covered {
            let works: Vec<_> = self.walls.iter().map(|w| w.monitor.work).collect();
            let c = coverage(&works, &watch::snapshot_windows());
            (c.per_monitor, c.all)
        } else {
            (vec![false; self.walls.len()], false)
        };
        let mut changed = Vec::new();
        for (wall, &covered) in self.walls.iter_mut().zip(&per_monitor) {
            if wall.drawing == covered {
                wall.drawing = !covered;
                changed.push((wall.id, wall.drawing));
            }
        }
        for (id, drawing) in changed {
            self.send(RenderCmd::SetDrawing { id, drawing });
        }
        self.pause.set_condition(AutoReason::Fullscreen, fullscreen);
        self.pause.set_condition(AutoReason::Covered, all_covered);
        self.apply_pause();
        let covered: Vec<String> =
            self.walls.iter().zip(&per_monitor).map(|(w, c)| format!("{}={c}", w.monitor.device)).collect();
        diag!(
            "reevaluate: fullscreen={fullscreen} covered=[{}] all_covered={all_covered} locked={} battery={} play={}",
            covered.join(", "),
            self.locked,
            self.on_battery,
            self.playing
        );
    }

    fn on_session_lock(&mut self, locked: bool) {
        self.locked = locked;
        self.pause.set_condition(AutoReason::Locked, locked);
        self.apply_pause();
        if !locked {
            self.reevaluate();
        }
    }

    fn set_on_battery(&mut self, on_battery: bool) {
        self.on_battery = on_battery;
        self.pause.set_condition(AutoReason::OnBattery, on_battery);
    }

    fn menu_state(&self) -> TrayMenuState {
        TrayMenuState {
            paused_manually: self.pause.is_manual(),
            fit: self.config.fit_mode,
            fps: self.config.fps_cap,
            pause_on_fullscreen: self.config.pause_on_fullscreen,
            pause_when_covered: self.config.pause_when_covered,
            pause_on_battery: self.config.pause_on_battery,
            start_with_windows: autostart::is_enabled(&REAL_KEYS)
                .map_err(|e| diag!("reading Start with Windows failed: {e}"))
                .unwrap_or(false),
        }
    }

    /// Hands the tray the state its next menu shows; called after anything the menu shows changed.
    fn cache_menu_state(&self) {
        if let Some(tray) = &self.tray {
            tray.set_menu_state(self.menu_state());
        }
    }

    fn on_tray_command(&mut self, cmd: MenuCommand) {
        self.run_tray_command(cmd);
        self.cache_menu_state();
    }

    fn run_tray_command(&mut self, cmd: MenuCommand) {
        match cmd {
            MenuCommand::ChooseFile => {
                if let Some(path) = pick_media_file(self.ui) {
                    match media_kind(&path) {
                        Err(e) => show_error(self.ui, &e.to_string()),
                        Ok(_) => {
                            self.chosen = Some(path.clone());
                            // After the frame check gave up there are no windows left.
                            if self.failure.take().is_some() {
                                let _ = self.reattach();
                            }
                            self.load(path);
                            self.arm_check(watchdog::FIRST_CHECK_MS);
                        }
                    }
                }
            }
            MenuCommand::TogglePause => {
                self.pause.set_manual(!self.pause.is_manual());
                self.apply_pause();
            }
            MenuCommand::Fit(mode) => {
                self.config.fit_mode = mode;
                self.send(RenderCmd::SetFit(mode));
                self.save();
            }
            MenuCommand::Fps(cap) => {
                self.config.fps_cap = cap;
                self.send(RenderCmd::SetFpsCap(cap));
                self.save();
            }
            MenuCommand::TogglePauseOnFullscreen => self.flip_toggle(|c| &mut c.pause_on_fullscreen),
            MenuCommand::TogglePauseWhenCovered => self.flip_toggle(|c| &mut c.pause_when_covered),
            MenuCommand::TogglePauseOnBattery => self.flip_toggle(|c| &mut c.pause_on_battery),
            MenuCommand::ToggleStartWithWindows => {
                let on = !self.menu_state().start_with_windows;
                if let Err(e) = exe_path().and_then(|exe| autostart::set_enabled(&REAL_KEYS, on, &exe)) {
                    show_error(self.ui, &format!("Could not change Start with Windows: {e}"));
                }
            }
            MenuCommand::Exit => self.exit(),
        }
    }

    fn flip_toggle(&mut self, field: impl FnOnce(&mut Config) -> &mut bool) {
        let f = field(&mut self.config);
        *f = !*f;
        self.pause.set_toggles(toggles(&self.config));
        self.reevaluate();
        self.save();
    }

    /// Explorer (re)started: the tray icon and the wallpaper windows are gone.
    fn on_taskbar_created(&mut self) {
        match &self.tray {
            Some(tray) => tray.readd(),
            None => {
                let name = self.current.as_deref().map(display_name);
                self.tray = Tray::add(self.ui, &status_text(&self.pause, name.as_deref()))
                    .map_err(|e| diag!("tray icon failed: {e}"))
                    .ok();
                self.cache_menu_state();
            }
        }
        let _ = self.reattach();
        self.reevaluate();
    }

    fn on_render(&mut self) {
        let Some(events) = self.render.as_ref().map(RenderHandle::drain_events) else { return };
        for e in events {
            match e {
                // A window appears only once it has a real frame, so there is no black flash.
                RenderEvent::FramePresented(id) => {
                    if let Some(wall) = self.walls.iter_mut().find(|w| w.id == id) {
                        wall.window.show();
                        wall.shown = true;
                    }
                }
                RenderEvent::SurfaceLost(id) => {
                    crate::log!("surface {id:?} lost");
                    if let Some(i) = self.walls.iter().position(|w| w.id == id) {
                        self.remove_wall(i);
                    }
                }
                RenderEvent::Loaded(path) => {
                    crate::log!("playing {}", path.display());
                    self.config.last_file = Some(path.clone());
                    self.current = Some(path);
                    self.save();
                    self.apply_pause();
                }
                RenderEvent::HeavyVideo { path, size, fps } => {
                    if self.chosen.as_ref() == Some(&path)
                        && let Some(tray) = &self.tray
                    {
                        let text = heavy_video_message(&display_name(&path), size, fps);
                        tray.notify_warning("NapWallpaper: heavy video", &text);
                    }
                }
                // The render thread reports each failure once, not once per monitor.
                RenderEvent::LoadFailed(_, e) | RenderEvent::PlaybackFailed(_, e) => {
                    crate::log!("error shown: {e}");
                    self.wanted = self.current.clone();
                    show_error(self.ui, &e.to_string());
                }
            }
        }
    }

    /// Creates a hidden window on `m`, gives it a fresh surface id and attaches its swap chain.
    /// The window shows on that surface's first `FramePresented`. A failure skips the monitor.
    fn add_wall(&mut self, monitor: MonitorInfo) {
        let Some(host) = &self.host else { return };
        match WallpaperWindow::create_attached(host, monitor.rect) {
            Ok(window) => {
                let wall = Wall { id: SurfaceId(self.next_id), monitor, window, drawing: true, shown: false };
                self.next_id += 1;
                let size = wall.window.client_size();
                crate::log!("{}: rect {:?}, window client {:?}", wall.monitor.device, wall.monitor.rect, size);
                self.send(RenderCmd::AttachSurface {
                    id: wall.id,
                    hwnd: wall.window.handle(),
                    size,
                    refresh_hz: wall.monitor.refresh_hz,
                });
                self.walls.push(wall);
            }
            Err(e) => crate::log!("{}: attach failed, skipped: {e}", monitor.device),
        }
    }

    /// Releases that wall's swap chain, then destroys its window.
    fn remove_wall(&mut self, index: usize) {
        let wall = self.walls.remove(index);
        if let Some(r) = &self.render {
            r.detach_surface(wall.id);
        }
        wall.destroy();
    }

    /// Releases every swap chain and destroys every window.
    fn remove_all_walls(&mut self) {
        if let Some(r) = &self.render {
            r.detach_all();
        }
        for wall in self.walls.drain(..) {
            wall.destroy();
        }
    }

    /// Starts over: new host, one new wall per current monitor. Without a desktop it stays
    /// detached until the next `TaskbarCreated` or layout change, and returns why.
    fn reattach(&mut self) -> Result<(), AttachError> {
        self.remove_all_walls();
        repaint_desktop();
        self.watch = None;
        let found = find_host();
        if let Err(e) = &found {
            crate::log!("attach: {e}");
        }
        self.host = found.as_ref().ok().copied();
        self.watch = self.host.as_ref().and_then(watch_host);
        if self.host.is_some() {
            let monitors = all_monitors();
            crate::log!("attach: {} monitor(s)", monitors.len());
            for m in monitors {
                self.add_wall(m);
            }
            self.arm_check(watchdog::FIRST_CHECK_MS);
        }
        found.map(|_| ())
    }

    /// Sends `Load` and remembers the file for the watchdog.
    fn load(&mut self, path: PathBuf) {
        crate::log!("load {}", path.display());
        self.wanted = Some(path.clone());
        self.send(RenderCmd::Load(path));
    }

    /// Starts the one-shot frame check, only when something should be on screen.
    fn arm_check(&self, ms: u32) {
        if self.wanted.is_some() || !self.walls.is_empty() {
            arm_watchdog(self.ui, ms);
        }
    }

    /// The frame check: every drawing monitor should show a real frame by now. Otherwise attach
    /// and load again, a bounded number of times, then remove the windows so the normal
    /// wallpaper shows. Nothing is armed again once it is done.
    fn on_watchdog(&mut self) {
        let waiting = if self.wanted.is_none() { 0 } else { self.walls.iter().filter(|w| w.drawing && !w.shown).count() };
        let decision = watchdog::check(self.retries, waiting);
        crate::log!("frame check: {waiting} monitor(s) without a frame, retries {}: {decision:?}", self.retries);
        match decision {
            Check::Done => {
                self.retries = 0;
                if self.failure.take().is_some() {
                    self.apply_pause();
                }
            }
            Check::Retry { after_ms } => {
                self.retries += 1;
                let _ = self.reattach();
                if let Some(p) = self.wanted.clone() {
                    self.load(p);
                }
                self.arm_check(after_ms);
            }
            Check::GiveUp => {
                self.retries = 0;
                self.remove_all_walls();
                repaint_desktop();
                cancel_watchdog(self.ui);
                self.failure = Some("couldn't show the wallpaper, see napwallpaper.log");
                self.apply_pause();
            }
        }
    }

    /// Explorer went away and took our windows with it; it posts one of these per window, so
    /// only the first one that finds a dead window does anything. Waits for `TaskbarCreated`.
    fn on_wallpaper_destroyed(&mut self) {
        if self.walls.iter().all(|w| w.window.handle().is_alive()) {
            return;
        }
        crate::log!("wallpaper window destroyed; waiting for Explorer");
        self.remove_all_walls();
    }

    fn on_layout_changed(&mut self) {
        let host_valid = self.host.as_ref().is_some_and(host_is_valid);
        let windows_alive = self.walls.iter().all(|w| w.window.handle().is_alive());
        match layout_action(host_valid, windows_alive) {
            LayoutAction::Reattach => {
                crate::log!("layout changed: reattach");
                let _ = self.reattach();
            }
            LayoutAction::Reposition => self.reposition(),
        }
        // A new monitor's coverage is known at once.
        self.reevaluate();
    }

    /// Follows plugged, unplugged and resized monitors, then moves every window, because
    /// Progman's client origin moves when a monitor left of or above the primary changes.
    fn reposition(&mut self) {
        let Some(host) = self.host else { return };
        let current = all_monitors();
        let attached: Vec<MonitorInfo> = self.walls.iter().map(|w| w.monitor.clone()).collect();
        let changes = monitor_changes(&attached, &current);
        diag!("layout changed: {changes:?}");
        let mut resized: Vec<String> = Vec::new();
        for change in changes {
            match change {
                MonitorChange::Removed(d) => {
                    if let Some(i) = self.walls.iter().position(|w| w.monitor.device == d) {
                        self.remove_wall(i);
                    }
                }
                MonitorChange::Added(d) => {
                    if let Some(m) = current.iter().find(|m| m.device == d) {
                        self.add_wall(m.clone());
                    }
                }
                MonitorChange::Resized(d) => resized.push(d),
            }
        }
        for wall in &mut self.walls {
            // Also picks up work-area changes, which come with scaling changes.
            if let Some(m) = current.iter().find(|m| m.device == wall.monitor.device) {
                wall.monitor = m.clone();
            }
            wall.window.set_rect(&host, wall.monitor.rect);
        }
        for d in resized {
            if let Some(wall) = self.walls.iter().find(|w| w.monitor.device == d) {
                self.send(RenderCmd::Resize {
                    id: wall.id,
                    size: wall.window.client_size(),
                    refresh_hz: wall.monitor.refresh_hz,
                });
            }
        }
    }

    /// Swap chains are released before their windows go away, then the normal wallpaper is
    /// repainted and the tray icon removed. Runs synchronously for `EndSession`, before
    /// Windows ends the session.
    fn exit(&mut self) {
        crate::log!("exit");
        cancel_watchdog(self.ui);
        self.watchers = None;
        self.watch = None;
        if let Some(r) = self.render.take() {
            r.shutdown();
        }
        for wall in self.walls.drain(..) {
            wall.destroy();
        }
        repaint_desktop();
        self.tray = None;
        Ui::quit();
        signal_cleanup_done();
    }
}

fn toggles(c: &Config) -> PauseToggles {
    PauseToggles { fullscreen: c.pause_on_fullscreen, covered: c.pause_when_covered, battery: c.pause_on_battery }
}
