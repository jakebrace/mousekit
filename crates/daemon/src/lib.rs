//! The always-running half of the app.
//!
//! Threads, all plain blocking code:
//! - the main thread watches for configured mice appearing ([`run`]);
//! - one reader thread per grabbed mouse node pushes its events through the
//!   engine and out of the virtual device (`reader`);
//! - one thread runs the focus backend, which calls `on_focus` whenever the
//!   focused window changes;
//! - the D-Bus library answers the control interface ([`service`]) on its
//!   own thread, and the tray library does the same for the tray icon.
//!
//! They share one [`State`] behind a mutex. Everything that changes the
//! state lives in `actions`, so the tray, the D-Bus interface and the focus
//! backend all go through the same code.

mod actions;
mod autostart;
mod edit;
mod hardware;
pub mod load;
mod reader;
pub mod service;
mod tray;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use mousekit_core::{Engine, Event, HardwareInfo, Trigger, Window};
use mousekit_focus::{FocusBackend, FocusEvent};
use mousekit_input::{Mouse, NodeInfo, VirtualMouse, list_nodes};

use crate::load::Loaded;

/// How often to look for mice appearing. Reading a directory once a second
/// costs nothing measurable; a udev monitor can replace it later.
const SCAN_INTERVAL: Duration = Duration::from_secs(1);
/// How far the wall clock must run ahead of the time spent awake, between
/// two scans, to count as having slept.
const RESUME_GAP: Duration = Duration::from_secs(5);

/// How long to wait before trying a failed focus backend again. At login the
/// daemon can start before the window manager is ready.
const FOCUS_RETRY: Duration = Duration::from_secs(5);

/// A button capture in progress: while it lasts, remapping is suspended and
/// every button pressed is recorded instead of acted on.
pub(crate) struct CaptureSession {
    /// The session ends by itself when nothing has been pressed for a
    /// while, so a client that vanishes cannot leave the mouse captured.
    pub deadline: Instant,
    /// Everything captured so far, each once.
    pub seen: Vec<Trigger>,
    /// Captured but not yet collected by `PollCapture`.
    pub unreported: Vec<Trigger>,
}

/// Everything the threads share.
pub(crate) struct State {
    pub loaded: Loaded,
    /// One engine per `[[device]]` block, same order as `loaded.config.devices`.
    pub engines: Vec<Engine>,
    pub output: VirtualMouse,
    pub paused: bool,
    /// The profile the focused window calls for: an index into
    /// `loaded.profiles`, or `None` for the default profile.
    pub auto_profile: Option<usize>,
    /// A profile forced from the tray or CLI; `None` means automatic.
    pub override_profile: Option<Option<usize>>,
    /// The profile the engines are using right now.
    pub active_profile: Option<usize>,
    /// The most recently focused app windows, newest first, one per window
    /// class. `status` lists them so you can look up a class for a profile.
    pub recent: Vec<Window>,
    /// Application windows open right now, as the focus backend last
    /// reported them.
    pub windows: Vec<Window>,
    /// "kde", or why focus switching is off.
    pub focus_status: String,
    pub focus_backend: Option<Arc<dyn FocusBackend>>,
    pub capture: Option<CaptureSession>,
    /// Each connected mouse's own sensor settings, same order as the
    /// config's devices; `None` while unknown or unsupported.
    pub hardware: Vec<Option<HardwareInfo>>,
    /// When to next try reading a mouse's sensor settings, and how many
    /// tries are left, for mice whose settings are still unknown. A mouse
    /// that was asleep at login does not answer until it wakes.
    pub hardware_retry: Vec<Option<(Instant, u32)>>,
    /// Nodes that currently have a reader thread.
    pub active: HashSet<PathBuf>,
    /// Scratch buffer for engine output.
    pub out: Vec<Event>,
    /// When the daemon started. Macro timing is measured from here.
    pub started: Instant,
    /// Poked whenever a macro starts, so the macro timer wakes up.
    pub macro_wake: Sender<()>,
    /// Poked whenever the config or the paused state changes, so mice whose
    /// own buttons are taken over follow (`hardware::sync_extra_buttons`).
    pub button_wake: Sender<()>,
    /// Poked whenever something the tray shows has changed.
    pub tray_refresh: Option<Sender<()>>,
}

pub(crate) type Shared = Arc<Mutex<State>>;

/// Locks the state. If another thread panicked while holding the lock, the
/// state may be half-updated, so the only safe move is to stop: exiting
/// releases the grab and gives the mouse back.
pub(crate) fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.lock().unwrap_or_else(|_| {
        log("internal error: a thread panicked; exiting so the mouse returns to normal");
        exit(1);
    })
}

/// The only way the daemon ends: gives taken-over mouse buttons back to
/// their mice first, then exits. Exiting closes every device, which drops
/// the grabs.
pub(crate) fn exit(code: i32) -> ! {
    hardware::give_back_all();
    std::process::exit(code);
}

pub(crate) fn log(message: &str) {
    eprintln!("mousekit: {message}");
}

/// Set by tests (`MOUSEKIT_INSTANCE=test`) to run a second, isolated
/// daemon: its own bus name and virtual device, and no tray, focus backend
/// or autostart file. Never set in normal use.
pub(crate) fn instance() -> Option<String> {
    std::env::var(mousekit_core::dbus::INSTANCE_VARIABLE)
        .ok()
        .filter(|name| !name.is_empty())
}

/// Runs the daemon. Returns only on a startup error; after that it runs
/// until `mousekit quit` or the process is killed.
pub fn run() -> Result<(), String> {
    let config_dir = load::config_dir()?;
    let loaded = load::load(&config_dir)?;
    log(&format!("config loaded from {}", config_dir.display()));
    for warning in &loaded.warnings {
        log(&format!("warning: {warning}"));
    }

    // Claim the bus name before touching any device, so a second daemon
    // stops here instead of fighting the first one for the mouse.
    let connection = service::claim_name()?;

    let isolated = instance();
    let output_name = match &isolated {
        Some(name) => format!("{} ({name})", VirtualMouse::NAME),
        None => VirtualMouse::NAME.to_string(),
    };
    let output = VirtualMouse::create(&output_name).map_err(|error| {
        format!(
            "cannot create the virtual device: {error}\n\
             Your user needs access to /dev/uinput; see packaging/udev/."
        )
    })?;

    let engines = loaded
        .config
        .devices
        .iter()
        .map(|_| Engine::new())
        .collect();
    for device in &loaded.config.devices {
        log(&format!("watching for \"{}\"", device.name));
    }

    let focus_backend: Option<Arc<dyn FocusBackend>> = match isolated {
        Some(_) => None,
        None => mousekit_focus::detect().map(Arc::from),
    };
    let focus_status = match &focus_backend {
        Some(backend) => backend.name().to_string(),
        None => "off (no backend for this desktop)".to_string(),
    };
    if focus_backend.is_none() {
        log("no focus backend; only the default profile is used unless you pick one by hand");
    }

    let hardware = loaded.config.devices.iter().map(|_| None).collect();
    let hardware_retry = loaded.config.devices.iter().map(|_| None).collect();
    let (macro_wake, macro_wakes) = mpsc::channel();
    let (button_wake, button_wakes) = mpsc::channel();
    let mut state = State {
        loaded,
        engines,
        output,
        paused: false,
        auto_profile: None,
        override_profile: None,
        active_profile: None,
        recent: Vec::new(),
        windows: Vec::new(),
        focus_status,
        focus_backend: focus_backend.clone(),
        capture: None,
        hardware,
        hardware_retry,
        active: HashSet::new(),
        out: Vec::new(),
        started: Instant::now(),
        macro_wake,
        button_wake,
        tray_refresh: None,
    };
    state.apply_profile();
    if isolated.is_none() {
        state.sync_autostart();
    }
    let shared: Shared = Arc::new(Mutex::new(state));

    let timer_state = shared.clone();
    thread::spawn(move || run_macro_timer(timer_state, macro_wakes));
    let button_state = shared.clone();
    thread::spawn(move || run_button_sync(button_state, button_wakes));
    handle_exits(shared.clone())?;

    service::serve(&connection, shared.clone())?;
    if isolated.is_none() {
        tray::start(shared.clone());
    }
    if let Some(backend) = focus_backend {
        let focus_state = shared.clone();
        thread::spawn(move || run_focus_backend(backend, focus_state));
    }

    watch_for_mice(shared)
}

/// A mouse whose buttons are taken over must get them back however the
/// daemon ends. Ctrl+C, logout (SIGTERM, SIGHUP) and a panic all go
/// through [`exit`]. Only SIGKILL or a power cut cannot, and then the next
/// start, or unplugging the mouse, gives them back.
fn handle_exits(shared: Shared) -> Result<(), String> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        hardware::give_back_all();
    }));

    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP])
        .map_err(|error| format!("cannot watch for signals: {error}"))?;
    thread::spawn(move || {
        for (count, signal) in signals.forever().enumerate() {
            if count == 0 {
                log(&format!("signal {signal} received; stopping"));
                // On its own thread, so a second signal still gets through
                // if stopping cleanly hangs.
                let shared = shared.clone();
                thread::spawn(move || actions::quit(&shared));
            } else {
                exit(1);
            }
        }
    });
    Ok(())
}

/// Takes over or gives back mouse buttons whenever woken. Wakes that pile
/// up while a round runs are handled by one more round.
fn run_button_sync(shared: Shared, wakes: Receiver<()>) {
    while wakes.recv().is_ok() {
        while wakes.try_recv().is_ok() {}
        hardware::sync_extra_buttons(&shared);
    }
}

/// Plays macros: sleeps until the next macro step is due, performs it, and
/// repeats. With no macro playing it sleeps until one starts.
fn run_macro_timer(shared: Shared, wakes: Receiver<()>) {
    loop {
        let wait = {
            let mut guard = lock(&shared);
            // Reborrow so the fields can be borrowed separately.
            let state = &mut *guard;
            let now = state.started.elapsed();
            let mut next: Option<Duration> = None;
            for engine in &mut state.engines {
                engine.advance(now, &mut state.out);
                next = match (next, engine.next_wake()) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            state.flush();
            next.map(|at| at.saturating_sub(state.started.elapsed()))
        };
        match wait {
            Some(wait) => {
                if wakes.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected) {
                    return;
                }
            }
            None => {
                if wakes.recv().is_err() {
                    return;
                }
            }
        }
        // Several pokes mean the same thing as one.
        while wakes.try_recv().is_ok() {}
    }
}

/// Keeps the focus backend running, retrying while it cannot start.
fn run_focus_backend(backend: Arc<dyn FocusBackend>, shared: Shared) {
    let mut last_reason = String::new();
    loop {
        {
            let mut state = lock(&shared);
            state.focus_status = backend.name().to_string();
        }
        let callback_state = shared.clone();
        let result = backend.run(Box::new(move |event| {
            let mut state = lock(&callback_state);
            match event {
                FocusEvent::Focused(window) => state.window_focused(window),
                FocusEvent::Windows(windows) => state.windows = windows,
            }
        }));
        // run() only returns when the backend cannot work.
        let reason = result.err().unwrap_or_else(|| "backend stopped".into());
        if reason != last_reason {
            log(&format!(
                "focus switching is off: {reason}; retrying every {} s",
                FOCUS_RETRY.as_secs()
            ));
            last_reason = reason.clone();
        }
        {
            let mut state = lock(&shared);
            state.focus_status = format!("off ({reason})");
            state.auto_profile = None;
            state.apply_profile();
        }
        thread::sleep(FOCUS_RETRY);
    }
}

/// The main loop: once a second, start a reader for any configured mouse
/// node that does not have one. Covers startup, replugging, and a wireless
/// mouse waking up, all the same way.
fn watch_for_mice(shared: Shared) -> ! {
    // Remember the last error so a persistent problem (no udev rule) is
    // logged once, not every second.
    let mut last_error: Option<(PathBuf, String)> = None;
    // `Instant` stands still while the computer sleeps and the wall clock
    // does not, so the wall clock running ahead means we just woke up.
    let mut tick = (Instant::now(), SystemTime::now());
    loop {
        let now = (Instant::now(), SystemTime::now());
        let awake = now.0.duration_since(tick.0);
        let passed = now.1.duration_since(tick.1).unwrap_or_default();
        tick = now;
        if passed > awake + RESUME_GAP {
            log("woke from sleep; applying DPI and report rate again");
            hardware::resync_all(&shared);
        }
        match list_nodes() {
            Ok(nodes) => {
                for node in nodes {
                    try_start_reader(&shared, node, &mut last_error);
                }
            }
            Err(error) => log(&format!("cannot list /dev/input: {error}")),
        }
        thread::sleep(SCAN_INTERVAL);
    }
}

fn try_start_reader(shared: &Shared, node: NodeInfo, last_error: &mut Option<(PathBuf, String)>) {
    let device_index = {
        let state = lock(shared);
        if state.active.contains(&node.path) {
            return;
        }
        let position = state
            .loaded
            .config
            .devices
            .iter()
            .position(|device| device.ids.contains(&node.id));
        match position {
            Some(index) => index,
            None => return,
        }
    };

    let mouse = match Mouse::open(&node.path) {
        Ok(mouse) => mouse,
        Err(error) => {
            let seen = (node.path.clone(), error.to_string());
            if last_error.as_ref() != Some(&seen) {
                log(&format!(
                    "found {} \"{}\" at {} but cannot open it yet: {error} (retrying; if this persists, the udev rule is missing)",
                    node.id,
                    node.name,
                    node.path.display()
                ));
                *last_error = Some(seen);
            }
            return;
        }
    };
    *last_error = None;

    lock(shared).active.insert(node.path.clone());
    let shared = shared.clone();
    thread::spawn(move || reader::run(shared, device_index, node, mouse));
}
