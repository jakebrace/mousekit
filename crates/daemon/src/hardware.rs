//! DPI and report rate: applying what `config.toml` asks for when a mouse
//! connects, and changing them on request.
//!
//! Talking to the mouse can take hundreds of milliseconds (or time out if it
//! is asleep), so none of it happens while the shared state is locked;
//! otherwise mouse movement would stall behind it.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use mousekit_core::{DeviceId, HardwareInfo};

use crate::{Shared, State, lock, log};

/// How long to wait between attempts to read a mouse that did not answer.
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// How many more attempts to make after the first, per connection.
const RETRIES: u32 = 30;

/// The mice whose buttons mousekit has taken over (by their IDs), so that
/// every way of stopping can give them back. A static rather than part of
/// `State`, so it works even when the state's lock is poisoned.
static TAKEN_OVER: Mutex<Vec<Vec<DeviceId>>> = Mutex::new(Vec::new());

/// Held for a whole round of taking over or giving back buttons, so two
/// rounds cannot interleave and leave a mouse in the older state.
static BUTTON_ROUND: Mutex<()> = Mutex::new(());

fn record_taken_over(ids: &[DeviceId], taken_over: bool) {
    let mut list = TAKEN_OVER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    list.retain(|entry| entry != ids);
    if taken_over {
        list.push(ids.to_vec());
    }
}

/// Gives every taken-over mouse its buttons back. Called on every way out:
/// quit, restart, a fatal error, a panic, Ctrl+C or logout. Blocks for a
/// few milliseconds per mouse.
pub(crate) fn give_back_all() {
    let list = std::mem::take(
        &mut *TAKEN_OVER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    for ids in list {
        if let Err(error) = mousekit_hw::give_back_extra_buttons(&ids) {
            log(&format!(
                "cannot give the mouse its own buttons back: {error} (unplug and replug it)"
            ));
        }
    }
}

/// What to do to one mouse.
#[derive(Default)]
struct Wanted {
    dpi: Option<u32>,
    polling_hz: Option<u32>,
    /// Take over (`true`) or give back (`false`) the mouse's own buttons;
    /// `None` leaves them as they are.
    extra_buttons: Option<bool>,
}

/// Opens the mouse, applies `wanted`, and returns the settings afterwards.
/// `Ok(None)` means no hardware backend can talk to this mouse.
///
/// Wanted values are written even when the mouse already reports them: a
/// mouse that reset itself while asleep is back on its onboard profile, and
/// writing is what takes it off that profile again.
fn apply(ids: &[DeviceId], wanted: &Wanted) -> Result<Option<HardwareInfo>, String> {
    let Some(mut hardware) = mousekit_hw::open(ids)? else {
        return Ok(None);
    };
    let before = hardware.info()?;
    if let Some(dpi) = wanted.dpi {
        if !before.dpi_values.contains(&dpi) {
            return Err(format!("this mouse does not support {dpi} DPI"));
        }
        hardware.set_dpi(dpi)?;
    }
    if let Some(hz) = wanted.polling_hz {
        if !before.polling_values.contains(&hz) {
            return Err(format!("this mouse does not support {hz} Hz"));
        }
        hardware.set_polling_hz(hz)?;
    }
    if let Some(take_over) = wanted.extra_buttons
        && before.has_extra_buttons
    {
        hardware.set_extra_buttons(take_over)?;
        record_taken_over(ids, take_over);
    }
    if wanted.dpi.is_none() && wanted.polling_hz.is_none() {
        return Ok(Some(before));
    }
    // Read back rather than assume, so what is shown is what the mouse says.
    Ok(Some(hardware.info()?))
}

/// Called when a mouse connects: starts reading its sensor settings in the
/// background, so the first mouse events are not delayed behind it.
pub(crate) fn start_sync(shared: &Shared, device_index: usize) {
    {
        let mut state = lock(shared);
        let supported = state
            .loaded
            .config
            .devices
            .get(device_index)
            .is_some_and(|device| mousekit_hw::is_supported(&device.ids));
        if !supported {
            return;
        }
        if let Some(retry) = state.hardware_retry.get_mut(device_index) {
            *retry = Some((Instant::now() + RETRY_INTERVAL, RETRIES));
        }
    }
    let shared = shared.clone();
    std::thread::spawn(move || sync(&shared, device_index));
}

/// Called when a mouse may have reset itself without its input device
/// disappearing, so nothing else would notice: it fell back to its onboard
/// profile and its own stored DPI. Treats the mouse's settings as unknown
/// and applies the config again; if it is not answering yet, the reader
/// thread retries while it is being used.
pub(crate) fn resync(shared: &Shared, device_index: usize) {
    if let Some(slot) = lock(shared).hardware.get_mut(device_index) {
        *slot = None;
    }
    start_sync(shared, device_index);
}

/// Called when the computer wakes from sleep, during which any mouse or its
/// receiver may have lost power.
pub(crate) fn resync_all(shared: &Shared) {
    let count = lock(shared).hardware.len();
    for device_index in 0..count {
        resync(shared, device_index);
    }
}

/// True when the mouse's settings are still unknown and it is time for
/// another attempt. Claims the attempt, so only one caller gets `true`.
pub(crate) fn retry_is_due(state: &mut State, device_index: usize) -> bool {
    if state.hardware.get(device_index).is_none_or(Option::is_some) {
        return false;
    }
    let Some(Some((due, left))) = state.hardware_retry.get_mut(device_index) else {
        return false;
    };
    if *left == 0 || Instant::now() < *due {
        return false;
    }
    *due = Instant::now() + RETRY_INTERVAL;
    *left -= 1;
    true
}

/// Applies the DPI and report rate saved in the config (if any) and
/// remembers the mouse's settings for the GUI. These settings are lost when
/// the mouse powers off, which is why they are applied on every connect.
///
/// If the mouse does not answer (a wireless mouse asleep at login), the
/// settings stay unknown and the reader thread tries again once the mouse
/// is being used.
pub(crate) fn sync(shared: &Shared, device_index: usize) {
    let (ids, wanted, name) = {
        let state = lock(shared);
        let Some(device) = state.loaded.config.devices.get(device_index) else {
            return;
        };
        (
            device.ids.clone(),
            Wanted {
                dpi: device.dpi,
                polling_hz: device.polling_hz,
                extra_buttons: Some(wants_extra_buttons(&state, device_index)),
            },
            device.name.clone(),
        )
    };
    let result = apply(&ids, &wanted);
    let mut state = lock(shared);
    let tries_left = match state.hardware_retry.get(device_index) {
        Some(Some((_, left))) => *left,
        _ => 0,
    };
    let Some(slot) = state.hardware.get_mut(device_index) else {
        return;
    };
    match result {
        Ok(Some(info)) => {
            log(&format!(
                "\"{name}\": {} DPI, {} Hz",
                info.dpi, info.polling_hz
            ));
            *slot = Some(info);
        }
        Ok(None) => {
            *slot = None;
            if tries_left == RETRIES {
                log(&format!(
                    "\"{name}\": DPI and report rate not readable yet (mouse asleep?); will retry when it is used"
                ));
            }
        }
        Err(error) => {
            *slot = None;
            if tries_left == RETRIES || tries_left == 0 {
                log(&format!(
                    "\"{name}\": cannot read or set DPI and report rate: {error}"
                ));
            }
        }
    }
}

/// Changes the DPI and/or report rate of a mouse now, and saves the new
/// values to `config.toml` so they are applied again on every connect.
pub(crate) fn set(
    shared: &Shared,
    device_index: usize,
    dpi: Option<u32>,
    polling_hz: Option<u32>,
) -> Result<(), String> {
    let ids = {
        let state = lock(shared);
        state
            .loaded
            .config
            .devices
            .get(device_index)
            .ok_or_else(|| format!("there is no device number {device_index}"))?
            .ids
            .clone()
    };
    let wanted = Wanted {
        dpi,
        polling_hz,
        extra_buttons: None,
    };
    let info = apply(&ids, &wanted)?.ok_or(
        "DPI and report rate are not available for this mouse (not connected, or not supported)",
    )?;

    let mut state = lock(shared);
    if let Some(slot) = state.hardware.get_mut(device_index) {
        *slot = Some(info.clone());
    }
    // Save what the mouse reports it is now using.
    state.save_hardware_settings(
        device_index,
        dpi.map(|_| info.dpi),
        polling_hz.map(|_| info.polling_hz),
    )
}

/// Whether a mouse's own buttons should be taken over right now: the
/// config asks for it and remapping is not paused. Paused means the mouse
/// behaves exactly as without mousekit, DPI buttons included.
fn wants_extra_buttons(state: &State, device_index: usize) -> bool {
    !state.paused
        && state
            .loaded
            .config
            .devices
            .get(device_index)
            .is_some_and(|device| device.extra_buttons)
}

/// Takes over or gives back the buttons of every connected mouse that has
/// them, to match the config and the paused state. Runs on its own thread
/// (see `run_button_sync`), woken whenever either changes.
pub(crate) fn sync_extra_buttons(shared: &Shared) {
    let _round = BUTTON_ROUND
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let work: Vec<(Vec<DeviceId>, bool, String)> = {
        let state = lock(shared);
        state
            .loaded
            .config
            .devices
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                state
                    .hardware
                    .get(*index)
                    .is_some_and(|info| info.as_ref().is_some_and(|info| info.has_extra_buttons))
            })
            .map(|(index, device)| {
                (
                    device.ids.clone(),
                    wants_extra_buttons(&state, index),
                    device.name.clone(),
                )
            })
            .collect()
    };
    for (ids, take_over, name) in work {
        let result = mousekit_hw::open(&ids).and_then(|hardware| match hardware {
            Some(mut hardware) => hardware.set_extra_buttons(take_over),
            None => Ok(()),
        });
        match result {
            Ok(()) => record_taken_over(&ids, take_over),
            Err(error) => log(&format!(
                "\"{name}\": cannot {} its own buttons: {error}",
                if take_over { "take over" } else { "give back" }
            )),
        }
    }
}
