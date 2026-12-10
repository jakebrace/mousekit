//! A stand-in for the mousekit daemon's D-Bus interface, for working on the
//! settings window on a machine with no mouse, no /dev/uinput and no KWin.
//! Throwaway: nothing in crates/ depends on it.
//!
//! It serves a made-up snapshot (a G502 X and an M65 PRO RGB, a few
//! profiles and running windows) and keeps edits in memory. A capture
//! session "presses" the buttons listed in MOCK_PRESS (comma-separated
//! event names, default BTN_TASK) a second after it starts.
//!
//!     MOUSEKIT_INSTANCE=mock cargo run --manifest-path spikes/mock-daemon/Cargo.toml
//!     MOUSEKIT_INSTANCE=mock cargo run -p mousekit -- gui

use std::sync::Mutex;
use std::time::{Duration, Instant};

use mousekit_core::dbus::{BUS_NAME, INSTANCE_VARIABLE, OBJECT_PATH};
use mousekit_core::snapshot::{AvailableMouse, DeviceSnapshot, HardwareInfo, WindowSummary};
use mousekit_core::{Config, DeviceConfig, Macro, Profile, Snapshot};
use zbus::fdo;
use zbus::interface;

struct Mock {
    snapshot: Mutex<Snapshot>,
    capture: Mutex<Option<(Instant, bool)>>,
}

fn failed(error: impl ToString) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

#[interface(name = "io.github.jakebrace.mousekit.Daemon1")]
impl Mock {
    fn status(&self) -> String {
        "mock daemon".into()
    }
    fn pause(&self) -> bool {
        self.set_paused(true)
    }
    fn resume(&self) -> bool {
        self.set_paused(false)
    }
    fn toggle(&self) -> bool {
        let paused = self.snapshot.lock().unwrap().paused;
        self.set_paused(!paused)
    }
    fn reload(&self) -> String {
        "reloaded (mock)".into()
    }
    fn set_override(&self, profile: &str) -> String {
        format!("profile: {profile}")
    }
    fn start_capture(&self) {
        *self.capture.lock().unwrap() = Some((Instant::now(), false));
    }
    fn poll_capture(&self) -> (bool, Vec<String>) {
        let mut capture = self.capture.lock().unwrap();
        let Some((started, reported)) = capture.as_mut() else {
            return (false, Vec::new());
        };
        if *reported || started.elapsed() < Duration::from_secs(1) {
            return (true, Vec::new());
        }
        *reported = true;
        let presses = std::env::var("MOCK_PRESS").unwrap_or_else(|_| "BTN_TASK".into());
        (true, presses.split(',').map(str::to_string).collect())
    }
    fn cancel_capture(&self) {
        *self.capture.lock().unwrap() = None;
    }
    fn quit(&self) {
        std::process::exit(0);
    }
    fn get_snapshot(&self) -> String {
        self.snapshot.lock().unwrap().to_toml()
    }
    fn save_profile(&self, original: &str, text: &str) -> fdo::Result<()> {
        let profile = Profile::from_toml(text).map_err(failed)?;
        let mut snapshot = self.snapshot.lock().unwrap();
        if original == snapshot.default_profile.name {
            snapshot.default_profile = profile;
        } else if let Some(slot) = snapshot.profiles.iter_mut().find(|p| p.name == original) {
            *slot = profile;
        } else {
            snapshot.profiles.push(profile);
        }
        Ok(())
    }
    fn delete_profile(&self, name: &str) {
        self.snapshot
            .lock()
            .unwrap()
            .profiles
            .retain(|p| p.name != name);
    }
    fn save_macro(&self, original: &str, text: &str) -> fdo::Result<()> {
        let one = Macro::from_toml(text).map_err(failed)?;
        let mut snapshot = self.snapshot.lock().unwrap();
        match snapshot.macros.iter_mut().find(|m| m.name == original) {
            Some(slot) => *slot = one,
            None => snapshot.macros.push(one),
        }
        Ok(())
    }
    fn delete_macro(&self, name: &str) {
        self.snapshot
            .lock()
            .unwrap()
            .macros
            .retain(|m| m.name != name);
    }
    fn save_device(&self, index: u32, text: &str) -> fdo::Result<()> {
        let device: DeviceConfig = toml::from_str(text).map_err(failed)?;
        let mut snapshot = self.snapshot.lock().unwrap();
        let slot = snapshot
            .devices
            .get_mut(index as usize)
            .ok_or_else(|| failed("no such device"))?;
        slot.config = device;
        Ok(())
    }
    fn add_device(&self, _id: &str, _name: &str) -> fdo::Result<()> {
        Err(failed("not in the mock"))
    }
    fn remove_device(&self, _index: u32) -> fdo::Result<()> {
        Err(failed("not in the mock"))
    }
    fn set_dpi(&self, index: u32, dpi: u32) {
        self.edit_hardware(index, |hardware| hardware.dpi = dpi);
    }
    fn set_polling_hz(&self, index: u32, hz: u32) {
        self.edit_hardware(index, |hardware| hardware.polling_hz = hz);
    }
    fn rename_control(&self, index: u32, old: &str, new: &str) -> fdo::Result<()> {
        let mut snapshot = self.snapshot.lock().unwrap();
        let device = snapshot
            .devices
            .get_mut(index as usize)
            .ok_or_else(|| failed("no such device"))?;
        for control in &mut device.config.controls {
            if control.label == old {
                control.label = new.to_string();
            }
        }
        let rename = |profile: &mut Profile| {
            if let Some(binding) = profile.bindings.remove(old) {
                profile.bindings.insert(new.to_string(), binding);
            }
        };
        rename(&mut snapshot.default_profile);
        snapshot.profiles.iter_mut().for_each(rename);
        Ok(())
    }
}

impl Mock {
    fn set_paused(&self, paused: bool) -> bool {
        self.snapshot.lock().unwrap().paused = paused;
        paused
    }
    fn edit_hardware(&self, index: u32, change: impl FnOnce(&mut HardwareInfo)) {
        let mut snapshot = self.snapshot.lock().unwrap();
        if let Some(hardware) = snapshot
            .devices
            .get_mut(index as usize)
            .and_then(|device| device.hardware.as_mut())
        {
            change(hardware);
        }
    }
}

fn sample() -> Snapshot {
    let config = Config::from_toml(
        r#"
        [[device]]
        ids = ["046d:409f"]
        name = "Logitech G502 X Lightspeed"
          [[device.control]]
          label = "M4"
          event = "BTN_SIDE"
          [[device.control]]
          label = "M5"
          event = "BTN_EXTRA"
          [[device.control]]
          label = "Middle"
          event = "BTN_MIDDLE"
        [[device]]
        ids = ["1b1c:1b2e"]
        name = "Corsair M65 PRO RGB"
        extra_buttons = true
          [[device.control]]
          label = "Sniper"
          event = "BTN_TASK"
          [[device.control]]
          label = "DPI up"
          event = "BTN_FORWARD"
        "#,
    )
    .expect("sample config");
    let default = Profile::from_toml(
        "name = \"Default\"\n[bindings]\nM5 = { type = \"key\", keys = [\"KEY_LEFTCTRL\", \"KEY_C\"] }\n",
    )
    .unwrap();
    let deadlock = Profile::from_toml(
        "name = \"Deadlock\"\n[match]\nwindow_class = [\"steam_app_1422450\"]\n[bindings]\nM4 = { type = \"key\", keys = [\"KEY_KP7\"] }\nSniper = { type = \"macro\", name = \"buy-combo\", mode = \"once\" }\n",
    )
    .unwrap();
    let combo = Macro::from_toml(
        "name = \"buy-combo\"\n[[step]]\ntype = \"key_down\"\nkey = \"KEY_B\"\n[[step]]\ntype = \"delay\"\nms = 25\n[[step]]\ntype = \"key_up\"\nkey = \"KEY_B\"\n",
    )
    .unwrap();
    let hardware = |dpi, max, extra| HardwareInfo {
        dpi,
        dpi_values: (100..=max).step_by(50).collect(),
        polling_hz: 1000,
        polling_values: vec![125, 250, 500, 1000],
        has_extra_buttons: extra,
    };
    let devices = config
        .devices
        .into_iter()
        .zip([hardware(1600, 25600, false), hardware(1000, 12000, true)])
        .map(|(config, hardware)| DeviceSnapshot {
            connected: true,
            config,
            hardware: Some(hardware),
        })
        .collect();
    let window = |class: &str, title: &str, exe: &str| WindowSummary {
        class: class.into(),
        title: title.into(),
        exe: exe.into(),
    };
    Snapshot {
        paused: false,
        active_profile: "Default".into(),
        override_profile: String::new(),
        focus_status: "kde".into(),
        default_profile: default,
        profiles: vec![deadlock],
        macros: vec![combo],
        devices,
        available_mice: vec![AvailableMouse {
            id: "1234:abcd".parse().unwrap(),
            name: "Another Mouse".into(),
        }],
        windows: vec![
            window("steam_app_1422450", "Deadlock", "deadlock.exe"),
            window("firefox", "Mozilla Firefox", "firefox"),
            window("org.kde.kate", "notes.txt — Kate", "kate"),
            window("org.kde.konsole", "~ : bash — Konsole", "konsole"),
        ],
    }
}

fn main() -> zbus::Result<()> {
    let bus_name = match std::env::var(INSTANCE_VARIABLE) {
        Ok(instance) if !instance.is_empty() => format!("{BUS_NAME}.{instance}"),
        _ => BUS_NAME.to_string(),
    };
    let mock = Mock {
        snapshot: Mutex::new(sample()),
        capture: Mutex::new(None),
    };
    let _connection = zbus::blocking::connection::Builder::session()?
        .name(bus_name.as_str())?
        .serve_at(OBJECT_PATH, mock)?
        .build()?;
    eprintln!("mock daemon serving {bus_name}");
    loop {
        std::thread::park();
    }
}
