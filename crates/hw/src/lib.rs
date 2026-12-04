//! Settings that live in the mouse's own firmware: sensor resolution (DPI)
//! and report rate. These are not input events, so the remapper cannot
//! change them; they are set by vendor-specific commands.
//!
//! Two backends exist, both spoken directly over the mouse's hidraw node:
//! Logitech's HID++ 2.0, and Corsair's older "NXP" protocol (only for the
//! mice listed in corsair_nxp.rs). Other vendors, or ratbagd, would be
//! further implementations of [`Hardware`].

mod corsair_nxp;
mod corsair_protocol;
mod hidpp;
mod hidraw;
mod protocol;

use mousekit_core::{DeviceId, HardwareInfo};

pub trait Hardware {
    /// Reads the current settings and what the mouse accepts.
    fn info(&mut self) -> Result<HardwareInfo, String>;
    /// Sets the sensor resolution. `dpi` must be one of the accepted values.
    fn set_dpi(&mut self, dpi: u32) -> Result<(), String>;
    /// Sets the report rate. `hz` must be one of the accepted values.
    fn set_polling_hz(&mut self, hz: u32) -> Result<(), String>;
    /// Takes over the buttons the mouse normally handles itself, so they
    /// arrive as ordinary input (`true`), or gives them back (`false`).
    /// Only for mice whose `info()` says `has_extra_buttons`.
    fn set_extra_buttons(&mut self, _take_over: bool) -> Result<(), String> {
        Err("this mouse has no buttons to take over".into())
    }
}

const LOGITECH: u16 = 0x046d;

/// Whether any backend could ever talk to a mouse with one of these IDs.
/// When this is false there is no point in trying [`open`] again later.
pub fn is_supported(ids: &[DeviceId]) -> bool {
    ids.iter()
        .any(|id| id.vendor == LOGITECH || corsair_nxp::supports(*id))
}

/// Opens a hardware backend for the mouse with one of these IDs.
///
/// `Ok(None)` means there is nothing to talk to: the mouse is not connected,
/// or no backend supports it. An error means it should have worked (a
/// supported, connected mouse) but did not, typically a permission problem.
pub fn open(ids: &[DeviceId]) -> Result<Option<Box<dyn Hardware>>, String> {
    for id in ids {
        if id.vendor == LOGITECH {
            if let Some(device) = hidpp::open(*id)? {
                return Ok(Some(Box::new(device)));
            }
        } else if corsair_nxp::supports(*id)
            && let Some(device) = corsair_nxp::open(*id)?
        {
            return Ok(Some(Box::new(device)));
        }
    }
    Ok(None)
}

/// Finds out how a Corsair mouse's sniper and DPI buttons can be read:
/// switches it to software mode with every button routed as HID, asks for
/// each button for `phase_length`, prints which report each press shows up
/// in, and puts the mouse back in hardware mode. Unplugging the mouse also restores
/// hardware mode if this is interrupted.
pub fn corsair_button_test(
    id: DeviceId,
    phase_length: std::time::Duration,
    print: &mut dyn FnMut(&str),
) -> Result<(), String> {
    corsair_nxp::button_test(id, phase_length, print)
}

/// Gives back the buttons of the mouse with one of these IDs, if mousekit
/// took them over: the mouse handles them itself again. For shutting down.
pub fn give_back_extra_buttons(ids: &[DeviceId]) -> Result<(), String> {
    match open(ids)? {
        Some(mut hardware) => hardware.set_extra_buttons(false),
        None => Ok(()),
    }
}

/// A read-only description of what the backend for this ID sees: its
/// hidraw nodes and the raw answers it gets. For testing a mouse remotely.
pub fn diagnose(id: DeviceId) -> String {
    if corsair_nxp::supports(id) {
        corsair_nxp::diagnose(id)
    } else {
        format!("no diagnostics for {id}; only Corsair mice have them so far\n")
    }
}
