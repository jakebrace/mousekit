//! Talking Corsair's NXP protocol to a wired Corsair mouse through the
//! hidraw node of its vendor interface.
//!
//! The mouse keeps six DPI stages and the DPI buttons cycle through them.
//! Setting a DPI puts it in stage 1 and leaves only that stage and the
//! sniper stage enabled, so the mouse stays on the value mousekit set: the
//! DPI buttons then do nothing, and the sniper button keeps its own value.
//! All of it is the live state, not the copy stored in the mouse, so
//! unplugging the mouse brings its own stages back (and mousekit applies
//! its value again on connect).

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use mousekit_core::{DeviceId, HardwareInfo};

use crate::corsair_protocol::{self as protocol, Ident, PACKET_LENGTH, Store};
use crate::{Hardware, hidraw};

pub(crate) const CORSAIR: u16 = 0x1b1c;

/// The mice this backend has been written for, with their highest DPI.
/// Other NXP mice would likely work, but nobody has tried them.
const MICE: &[(u16, u32)] = &[
    // M65 PRO RGB, wired.
    (0x1b2e, 12000),
    // M65 RGB Elite, wired.
    (0x1b5a, 18000),
];

/// ckb-next waits up to two seconds for a reply.
const REPLY_TIMEOUT: Duration = Duration::from_secs(1);
/// A short pause after each command, so the mouse is not sent packets
/// faster than it handles them.
const COMMAND_GAP: Duration = Duration::from_millis(5);

pub(crate) fn supports(id: DeviceId) -> bool {
    max_dpi(id).is_some()
}

fn max_dpi(id: DeviceId) -> Option<u32> {
    (id.vendor == CORSAIR)
        .then(|| MICE.iter().find(|(product, _)| *product == id.product))
        .flatten()
        .map(|(_, max)| *max)
}

pub(crate) struct CorsairNxp {
    node: File,
    max_dpi: u32,
    /// The last settings read or set. After a report rate change the mouse
    /// reconnects and stops answering on this node, so these are returned
    /// instead of reading.
    last: Option<HardwareInfo>,
    reconnecting: bool,
}

/// The vendor interface nodes of the mouse: the ones whose report
/// descriptor declares Corsair's usage page. Writing commands to the
/// ordinary mouse interface would do nothing useful.
fn command_nodes(id: DeviceId) -> Vec<std::path::PathBuf> {
    hidraw::nodes_for(id)
        .into_iter()
        .filter(|node| {
            hidraw::report_descriptor(node).is_some_and(|d| protocol::is_command_interface(&d))
        })
        .collect()
}

pub(crate) fn open(id: DeviceId) -> Result<Option<CorsairNxp>, String> {
    let Some(max_dpi) = max_dpi(id) else {
        return Ok(None);
    };
    let mut denied = None;
    for path in command_nodes(id) {
        let node = match hidraw::open(&path) {
            Ok(node) => node,
            Err(hidraw::OpenError::Denied) => {
                denied = Some(path);
                continue;
            }
            Err(hidraw::OpenError::Other) => continue,
        };
        let mut device = CorsairNxp {
            node,
            max_dpi,
            last: None,
            reconnecting: false,
        };
        if device
            .ident()
            .is_ok_and(|ident| ident.device_type == protocol::TYPE_MOUSE)
        {
            return Ok(Some(device));
        }
    }
    match denied {
        Some(path) => Err(hidraw::denied_message(&path)),
        None => Ok(None),
    }
}

impl CorsairNxp {
    fn send(&mut self, packet: &[u8; PACKET_LENGTH]) -> Result<(), String> {
        self.node
            .write_all(&protocol::frame(packet))
            .map_err(|error| format!("cannot write to the mouse: {error}"))?;
        thread::sleep(COMMAND_GAP);
        Ok(())
    }

    /// Sends a read and waits for its reply.
    fn read(&mut self, request: &[u8; PACKET_LENGTH]) -> Result<Vec<u8>, String> {
        self.send(request)?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        hidraw::read_until(&mut self.node, deadline, |report| {
            protocol::answers(request, report).then(|| report.to_vec())
        })?
        .ok_or_else(|| "the mouse did not answer".into())
    }

    fn ident(&mut self) -> Result<Ident, String> {
        let reply = self.read(&protocol::get_ident())?;
        protocol::parse_ident(&reply).ok_or_else(|| "the mouse sent a short reply".into())
    }

    /// The DPI the mouse is using now. The live values are tried first;
    /// if the mouse does not answer for those, the stored ones, which are
    /// what it starts with.
    fn current_dpi(&mut self) -> Result<u32, String> {
        let mut last_error = String::new();
        for store in [Store::Live, Store::Saved] {
            let stage = self
                .read(&protocol::get_stage(store))
                .and_then(|reply| protocol::parse_stage(&reply).ok_or("bad DPI stage".into()));
            let dpi = stage.and_then(|stage| {
                let reply = self.read(&protocol::get_stage_dpi(stage, store))?;
                protocol::parse_stage_dpi(&reply).ok_or_else(|| "bad DPI value".into())
            });
            match dpi {
                Ok(dpi) => return Ok(dpi),
                Err(error) => last_error = error,
            }
        }
        Err(format!("cannot read the DPI: {last_error}"))
    }
}

impl Hardware for CorsairNxp {
    fn info(&mut self) -> Result<HardwareInfo, String> {
        if self.reconnecting
            && let Some(last) = &self.last
        {
            return Ok(last.clone());
        }
        let ident = self.ident()?;
        let info = HardwareInfo {
            dpi: self.current_dpi()?,
            dpi_values: protocol::dpi_values(self.max_dpi),
            polling_hz: ident.polling_hz.unwrap_or(0),
            polling_values: protocol::RATES_HZ.to_vec(),
        };
        self.last = Some(info.clone());
        Ok(info)
    }

    fn set_dpi(&mut self, dpi: u32) -> Result<(), String> {
        let value = u16::try_from(dpi)
            .ok()
            .filter(|_| (100..=self.max_dpi).contains(&dpi))
            .ok_or_else(|| format!("{dpi} DPI is out of range"))?;
        let stage = protocol::MOUSEKIT_STAGE;
        // The order matters: a stage must be enabled before it is selected.
        self.send(&protocol::set_stage_dpi(stage, value))?;
        self.send(&protocol::set_stage_mask(
            1 << stage | 1 << protocol::SNIPER_STAGE,
        ))?;
        self.send(&protocol::set_stage(stage))?;
        if let Some(last) = &mut self.last {
            last.dpi = dpi;
        }
        Ok(())
    }

    fn set_polling_hz(&mut self, hz: u32) -> Result<(), String> {
        let interval = protocol::interval_ms(hz)
            .ok_or_else(|| format!("{hz} Hz is not a rate the protocol can express"))?;
        // The mouse disconnects and reconnects after this command, and the
        // daemon applies the configured rate again on every connect. Only
        // sending it when it changes is what stops that from looping.
        if self.ident()?.polling_hz == Some(hz) {
            return Ok(());
        }
        self.send(&protocol::set_poll_interval(interval))?;
        self.reconnecting = true;
        if let Some(last) = &mut self.last {
            last.polling_hz = hz;
        }
        Ok(())
    }
}

/// A read-only report of what this backend sees for a Corsair mouse, for
/// someone testing a mouse that nobody here has: every hidraw node, whether
/// it is the vendor interface, and the raw identification reply.
pub(crate) fn diagnose(id: DeviceId) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let nodes = hidraw::nodes_for(id);
    if nodes.is_empty() {
        let _ = writeln!(out, "no hidraw nodes for {id}");
    }
    for path in nodes {
        let vendor =
            hidraw::report_descriptor(&path).is_some_and(|d| protocol::is_command_interface(&d));
        let _ = writeln!(
            out,
            "{}: {}",
            path.display(),
            if vendor {
                "Corsair vendor interface"
            } else {
                "other interface"
            }
        );
        if vendor {
            describe_node(&path, &mut out);
        }
    }
    out
}

fn describe_node(path: &Path, out: &mut String) {
    use std::fmt::Write as _;
    // The firmware version as USB reports it (bcdDevice), readable even if
    // the mouse never answers. Before 1.20 the mouse takes commands as
    // control transfers, which this backend does not send yet.
    if let Some(version) = hidraw::usb_device_version(path) {
        let _ = writeln!(out, "  USB device version (firmware): {version}");
    }
    let node = match hidraw::open(path) {
        Ok(node) => node,
        Err(hidraw::OpenError::Denied) => {
            let _ = writeln!(out, "  {}", hidraw::denied_message(path));
            return;
        }
        Err(hidraw::OpenError::Other) => {
            let _ = writeln!(out, "  cannot open it");
            return;
        }
    };
    let mut device = CorsairNxp {
        node,
        max_dpi: 0,
        last: None,
        reconnecting: false,
    };
    match device.read(&protocol::get_ident()) {
        Ok(reply) => {
            let hex: Vec<String> = reply.iter().map(|byte| format!("{byte:02x}")).collect();
            let _ = writeln!(out, "  identification reply: {}", hex.join(" "));
            if let Some(ident) = protocol::parse_ident(&reply) {
                let _ = writeln!(
                    out,
                    "  firmware {}, ID {:04x}:{:04x}, type {:#04x}, report rate {:?} Hz",
                    protocol::firmware_text(ident.firmware),
                    ident.vendor,
                    ident.product,
                    ident.device_type,
                    ident.polling_hz
                );
            }
        }
        Err(error) => {
            let _ = writeln!(out, "  no identification reply: {error}");
        }
    }
}
